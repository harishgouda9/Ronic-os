import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { siteRedirect } from "../src/site/account.ts";
import { doorStatus, MCP_URL, toolNames } from "../src/site/door.ts";
import { CHECKSUMS_URL, downloads, primaryDownload } from "../src/site/downloads.ts";

const root = path.resolve(import.meta.dirname, "..");

test("the download button matches the visitor's computer", () => {
  assert.equal(primaryDownload("Mozilla/5.0 (Windows NT 10.0)").id, "windows");
  assert.equal(primaryDownload("Mozilla/5.0 (Macintosh; Intel Mac OS X)").id, "mac");
  assert.equal(primaryDownload("Mozilla/5.0 (X11; Linux x86_64)").id, "linux");
  assert.equal(primaryDownload("Mozilla/5.0 (Linux; Android 14)").id, "windows");
  assert.match(primaryDownload("").href, /Ronic\.OS_\d+\.\d+\.\d+_x64-setup\.exe$/);
  assert.equal(downloads.length, 5);
  assert.equal(CHECKSUMS_URL, "/SHA256SUMS.txt");
  const checksums = fs.readFileSync(path.join(root, "public", "SHA256SUMS.txt"), "utf8");
  const checkedFiles = checksums.split(/\r?\n/).map((line) => line.match(/^[a-f0-9]{64}  (.+)$/)?.[1]);
  for (const { href } of downloads) {
    const file = new URL(href).pathname.split("/").at(-1);
    assert.ok(checkedFiles.includes(file), `Missing checksum for ${file}`);
  }
});

test("site sign-in returns to this website", () => {
  assert.equal(siteRedirect("https://ronicos.vercel.app/pricing?code=1", "https://ronicos.vercel.app"), "https://ronicos.vercel.app/pricing");
  assert.equal(siteRedirect("https://evil.test/steal", "https://ronicos.vercel.app"), "https://ronicos.vercel.app");
  assert.equal(siteRedirect("", "https://ronicos.vercel.app"), "https://ronicos.vercel.app");
});

test("the site reads the MCP door's real reply", () => {
  assert.equal(MCP_URL, "https://www.ronicos.com/mcp");
  assert.deepEqual(doorStatus(503, '{"error":"door is not configured"}'), { ok: false, detail: "door is not configured" });
  assert.equal(doorStatus(401, '{"error":"unauthorized"}').ok, false);
  assert.deepEqual(doorStatus(401, '{"error":"unauthorized"}', 'Bearer resource_metadata="https://www.ronicos.com/.well-known/oauth-protected-resource/mcp"'), {
    ok: true,
    detail: "The desktop is reachable. Complete OAuth in your app to use its tools.",
  });
  assert.deepEqual(doorStatus(200, '{"result":{"serverInfo":{"name":"ronic","version":"2"}}}'), { ok: true, detail: "ronic 2" });
  assert.deepEqual(doorStatus(200, 'event: message\ndata: {"result":{"serverInfo":{"name":"ronic","version":"2"}}}\n'), { ok: true, detail: "ronic 2" });
  assert.deepEqual(doorStatus(200, '{"error":{"message":"session required"}}'), { ok: false, detail: "session required" });
  assert.deepEqual(doorStatus(404, "<!doctype html><html></html>"), { ok: false, detail: "The door answered HTTP 404." });
  assert.deepEqual(toolNames('data: {"result":{"tools":[{"name":"read_file"},{"name":""},{"name":"list_files"}]}}\n'), ["read_file", "list_files"]);
});

test("public privacy and terms pages exist and cover Google user data", () => {
  const privacy = fs.readFileSync(path.join(root, "public", "privacy.html"), "utf8");
  const terms = fs.readFileSync(path.join(root, "public", "terms.html"), "utf8");

  for (const [name, html] of [["privacy", privacy], ["terms", terms]]) {
    assert.match(html, /<!doctype html>/i, `${name} is a standalone HTML page`);
    assert.match(html, /<h1>[^<]*(Privacy Policy|Terms of Service)</i, `${name} has a real heading`);
    assert.doesNotMatch(html, /<script\b/i, `${name} needs no script to render (Google fetches it without JS)`);
  }

  // Google verification checks that the privacy policy explains its Google data use.
  assert.match(privacy, /Google API Services User Data Policy/);
  assert.match(privacy, /Limited Use/);
  assert.match(privacy, /myaccount\.google\.com\/permissions/);
  assert.match(privacy, /(not|do not)[^.]*(sell|sold)/i);
  assert.match(privacy, /Gmail/i);
  assert.match(privacy, /gmail|Google Docs|Google Sheets|Google Calendar/i);

  // The clean URLs Google will be given are routed to the static files.
  const vercel = JSON.parse(fs.readFileSync(path.join(root, "vercel.json"), "utf8"));
  const routes = Object.fromEntries(vercel.rewrites.map((r) => [r.source, r.destination]));
  assert.equal(routes["/privacy"], "/privacy.html");
  assert.equal(routes["/terms"], "/terms.html");
});
