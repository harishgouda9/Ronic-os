import assert from "node:assert/strict";
import test from "node:test";
import fs from "node:fs";

test("user query highlight stays cool gray for every bot", () => {
  const css = fs.readFileSync(new URL("../src/styles.css", import.meta.url), "utf8");
  const light = css.slice(css.indexOf(":root {"), css.indexOf(':root[data-theme="dark"]'));
  const dark = css.slice(css.indexOf(':root[data-theme="dark"]'), css.indexOf(':root[data-theme="contrast"]'));
  for (const block of [light, dark]) {
    assert.match(block, /--user-bg:\s*#CBCBCB/);
    assert.match(block, /--user-border:\s*#B0B0B0/);
    assert.match(block, /--user-ink:\s*#111111/);
  }
  const chat = fs.readFileSync(new URL("../src/screens/chat.tsx", import.meta.url), "utf8");
  assert.equal(chat.includes("lightUserHighlight"), false);
  assert.equal(chat.includes("userHighlight"), false);
});
