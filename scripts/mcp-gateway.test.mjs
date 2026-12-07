import assert from "node:assert/strict";
import test from "node:test";
import {
  authHeaders,
  forwardHeaders,
  hashToken,
  choosePublicAddress,
  isPrivateAddress,
  newGatewayToken,
  openSecret,
  parseUpstream,
  rpcMessage,
  safeHeaderName,
  sealSecret,
  siteOrigin,
  slugFor,
  toolsFromRpc,
} from "../api/_lib/gateway.mjs";

test("only public https MCP endpoints are accepted", () => {
  assert.equal(parseUpstream("https://mcp.example.com/mcp")?.hostname, "mcp.example.com");
  for (const bad of [
    "http://mcp.example.com/mcp",
    "https://localhost/mcp",
    "https://127.0.0.1/mcp",
    "https://10.0.0.1/mcp",
    "https://169.254.169.254/latest",
    "https://mcp.internal/mcp",
    "https://user:pass@mcp.example.com/mcp",
    "not a url",
  ]) {
    assert.equal(parseUpstream(bad), null, bad);
  }
});

test("private v4 and v6 ranges are refused", () => {
  for (const address of ["127.0.0.1", "10.1.2.3", "172.20.0.1", "192.168.1.1", "169.254.169.254", "100.64.0.1", "0.0.0.0", "224.0.0.1"]) {
    assert.equal(isPrivateAddress(address), true, address);
  }
  for (const address of ["8.8.8.8", "1.1.1.1", "104.18.1.1"]) {
    assert.equal(isPrivateAddress(address), false, address);
  }
  for (const address of ["::1", "::", "fc00::1", "fd12::1", "fe80::1", "ff02::1", "::ffff:127.0.0.1", "::a9fe:a9fe", "0:0:0:0:0:ffff:a9fe:a9fe", "::127.0.0.1", "64:ff9b::169.254.169.254", "::ffff:0:a9fe:a9fe"]) {
    assert.equal(isPrivateAddress(address), true, address);
  }
  assert.equal(isPrivateAddress("2606:4700:4700::1111"), false);
  assert.equal(isPrivateAddress("2001:ffff::1"), false);
  assert.equal(parseUpstream("https://[::169.254.169.254]/"), null);
  assert.equal(parseUpstream("https://[2606:4700:4700::1111]/")?.hostname, "[2606:4700:4700::1111]");
  assert.equal(choosePublicAddress(["1.1.1.1", "169.254.169.254"]), "1.1.1.1");
  assert.throws(() => choosePublicAddress(["10.0.0.1", "::a9fe:a9fe"]));
});

test("upstream credentials round-trip only with the gateway key", () => {
  const sealed = sealSecret("sk_live_123", "gateway-secret-key");
  assert.notEqual(sealed, "sk_live_123");
  assert.equal(openSecret(sealed, "gateway-secret-key"), "sk_live_123");
  assert.throws(() => openSecret(sealed, "another-gateway-key"));
  assert.equal(sealSecret("", "gateway-secret-key"), "");
  assert.equal(openSecret("", "gateway-secret-key"), "");
});

test("gateway tokens are random, prefixed, and stored as a hash", () => {
  const one = newGatewayToken();
  const two = newGatewayToken();
  assert.match(one, /^rgw_[A-Za-z0-9_-]{40,}$/);
  assert.notEqual(one, two);
  assert.match(hashToken(one), /^[0-9a-f]{64}$/);
  assert.equal(hashToken(one), hashToken(one));
});

test("request headers cross the gateway without the client secret or hops", () => {
  const req = {
    headers: {
      authorization: "Bearer rgw_client_token",
      cookie: "session=1",
      host: "evil.example",
      "content-type": "application/json",
      "mcp-session-id": "s1",
    },
  };
  const headers = forwardHeaders(req, { auth_kind: "bearer", auth_header: "authorization" }, "upstream-key");
  assert.equal(headers.authorization, "Bearer upstream-key");
  assert.equal(headers.cookie, undefined);
  assert.equal(headers.host, undefined);
  assert.equal(headers["mcp-session-id"], "s1");
  assert.deepEqual(authHeaders({ auth_kind: "header", auth_header: "x-api-key" }, "key-1"), { "x-api-key": "key-1" });
  assert.deepEqual(authHeaders({ auth_kind: "none" }, "ignored"), {});
});

test("custom header names cannot overwrite MCP or hop headers", () => {
  assert.equal(safeHeaderName("x-api-key"), "x-api-key");
  assert.equal(safeHeaderName("X-API-Key"), "x-api-key");
  assert.equal(safeHeaderName("host"), "");
  assert.equal(safeHeaderName("content-type"), "");
  assert.equal(safeHeaderName("bad header"), "");
});

test("JSON and SSE MCP replies parse the same way", () => {
  const json = rpcMessage('{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"read","description":"Read"}]}}', 2);
  assert.equal(json.result.tools[0].name, "read");
  const sse = rpcMessage('event: message\ndata: {"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"write"}]}}\n\n', 2);
  assert.equal(sse.result.tools[0].name, "write");
  assert.deepEqual(toolsFromRpc(sse), [{ name: "write", description: "" }]);
  assert.equal(rpcMessage("not json", 1), null);
  assert.equal(rpcMessage('{"jsonrpc":"2.0","id":99,"result":{}}', 1), null);
  const splitEvent = 'data: {"jsonrpc":"2.0",\ndata: "id":2,"result":{}}\n\n';
  assert.equal(rpcMessage(splitEvent, 2).id, 2);
});

test("the public origin follows the site door, not a spoofed header", () => {
  assert.equal(siteOrigin({ headers: { "x-forwarded-host": "www.ronicos.com" } }), "https://www.ronicos.com");
  assert.equal(siteOrigin({ headers: { "x-forwarded-host": "ronicos.com" } }), "https://ronicos.com");
  assert.equal(siteOrigin({ headers: { host: "evil.example" } }), "https://www.ronicos.com");
});

test("slugs stay readable and bounded", () => {
  const slug = slugFor("Acme CRM / Production");
  assert.match(slug, /^acme-crm-production-[0-9a-f]{8}$/);
  assert.equal(slugFor("").startsWith("mcp-"), true);
});
