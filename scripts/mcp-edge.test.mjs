import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { Readable } from "node:stream";
import proxy from "../api/mcp.mjs";
import register from "../api/mcp-register.mjs";
import { allowedUpstream, doorRejectError, sameSecret, targetUrl } from "../api/_lib/edge.mjs";

test("oauth query is preserved and dot-dot is rejected", () => {
  const upstream = "https://example-words.trycloudflare.com";
  assert.equal(allowedUpstream(upstream), true);
  assert.equal(allowedUpstream("https://evil.example"), false);
  assert.equal(allowedUpstream("http://example-words.trycloudflare.com"), false);
  assert.equal(allowedUpstream("https://example-words.trycloudflare.com/mcp"), false);
  const raw = "https://www.ronicos.com/api/mcp?ronic_path=%2Fauthorize&response_type=code&redirect_uri=https%3A%2F%2Fchatgpt.com%2Fconnector_platform_oauth_redirect&code_challenge=abc-DEF_0&resource=https%3A%2F%2Fwww.ronicos.com%2Fmcp";
  const next = new URL(targetUrl(upstream, raw));
  assert.equal(next.origin, upstream);
  assert.equal(next.pathname, "/authorize");
  assert.equal(next.searchParams.get("response_type"), "code");
  assert.equal(next.searchParams.get("redirect_uri"), "https://chatgpt.com/connector_platform_oauth_redirect");
  assert.equal(next.searchParams.get("code_challenge"), "abc-DEF_0");
  assert.equal(next.searchParams.get("resource"), "https://www.ronicos.com/mcp");
  assert.equal(next.searchParams.get("ronic_path"), null);
  assert.equal(targetUrl(upstream, "https://www.ronicos.com/api/mcp?ronic_path=%2F..%2Ftoken"), null);
  assert.equal(targetUrl(upstream, "https://www.ronicos.com/api/mcp?ronic_path=%2Fauthorize%5Ctoken"), null);
  assert.equal(targetUrl(upstream, "https://www.ronicos.com/api/mcp?ronic_path=%2Fsecret"), null);
  assert.equal(targetUrl("https://evil.example", raw), null);
});

test("a failed door read names the side that must change", () => {
  assert.equal(doorRejectError(401), "door database key is not authorized");
  assert.equal(doorRejectError(403), "door database key is not authorized");
  assert.equal(doorRejectError(404), "door database schema is not deployed");
  assert.equal(doorRejectError(500), "door rejected the tunnel");
});

test("the door secret is not the bridge token a caller invents", () => {
  const secret = "desktop-and-vercel-1";
  assert.equal(sameSecret(secret, secret), true);
  assert.equal(sameSecret(secret, "a".repeat(64)), false);
  assert.equal(sameSecret("", secret), false);
  assert.equal(sameSecret("short", "short"), false);
  assert.equal(sameSecret("é".repeat(16), "e".repeat(16)), false);
});

test("the deployed routes carry discovery, consent polling and form or JSON bodies", async (t) => {
  const routes = JSON.parse(readFileSync(new URL("../vercel.json", import.meta.url))).rewrites;
  const upstream = "https://desktop-test.trycloudflare.com";
  const site = "https://www.ronicos.com";
  for (const path of ["/mcp", "/authorize", "/register", "/token", "/revoke", "/oauth/pending", "/.well-known/oauth-protected-resource/mcp", "/.well-known/oauth-authorization-server"]) {
    const route = routes.find((r) => r.source === path);
    assert.equal(targetUrl(upstream, site + route.destination), upstream + path);
    assert.equal(targetUrl(upstream, site + path), upstream + path);
  }
  const env = { SUPABASE_URL: "https://registry.test", SUPABASE_SERVICE_ROLE_KEY: "test-key", MCP_DOOR_SECRET: "test-registration-secret" };
  for (const [name, value] of Object.entries(env)) {
    const previous = process.env[name];
    process.env[name] = value;
    t.after(() => { if (previous === undefined) delete process.env[name]; else process.env[name] = previous; });
  }
  const calls = [];
  t.mock.method(globalThis, "fetch", async (url, init) => {
    calls.push({ url, init });
    if (url.startsWith(env.SUPABASE_URL)) return Response.json(upstream);
    if (url.includes("/oauth/pending?ticket=")) return new Response(null, {status:302, headers:{location:"https://claude.ai/api/mcp/auth_callback?code=test"}});
    if (url.endsWith("/mcp")) return Response.json({error:"unauthorized"}, {status:401, headers:{"www-authenticate":`Bearer resource_metadata="${site}/.well-known/oauth-protected-resource/mcp"`}});
    return Response.json({ok:true});
  });
  const request = async (handler, method, url, body, type = "application/json", query = {}) => {
    const req = Object.assign(Readable.from([]), {method, url, query, body, headers: {host:"www.ronicos.com", cookie:"site-session", "content-type":type}});
    const res = {headers:{}, setHeader(k,v) { this.headers[k.toLowerCase()] = v; }, end(data) { this.data = data; }};
    await handler(req,res);
    return res;
  };
  assert.equal((await request(proxy,"OPTIONS","/mcp")).statusCode,204);
  assert.equal(calls.length,0);
  const challenge = await request(proxy,"POST","/mcp",{jsonrpc:"2.0",id:1,method:"initialize"});
  assert.equal(challenge.statusCode,401);
  assert.match(challenge.headers["www-authenticate"], /resource_metadata=/);
  assert.match(challenge.headers["access-control-expose-headers"], /WWW-Authenticate/);
  assert.equal(JSON.parse(calls.at(-1).init.body).method,"initialize");
  assert.equal(calls.at(-1).init.headers.cookie,undefined);
  assert.equal(calls.at(-1).init.headers["x-ronic-door"],"www.ronicos.com");
  const poll = await request(proxy,"GET","/api/mcp?ronic_path=%2Foauth%2Fpending&ticket=abc");
  assert.equal(poll.statusCode,302);
  assert.equal(poll.headers.location,"https://claude.ai/api/mcp/auth_callback?code=test");
  assert.equal(calls.at(-1).url,upstream+"/oauth/pending?ticket=abc");
  await request(proxy,"GET","/api/mcp",undefined,"application/json",{ronic_path:"/oauth/pending",ticket:"abc"});
  assert.equal(calls.at(-1).url,upstream+"/oauth/pending?ticket=abc");
  await request(proxy,"POST","/token",{grant_type:"authorization_code",code:"a+b"},"application/x-www-form-urlencoded");
  assert.equal(calls.at(-1).init.body.toString(),"grant_type=authorization_code&code=a%2Bb");
  const added = await request(register,"POST","/api/mcp-register",{upstream,token:"0".repeat(64),secret:env.MCP_DOOR_SECRET});
  assert.equal(added.statusCode,200);
  assert.equal(JSON.parse(calls.at(-1).init.body).p_upstream,upstream);
});
