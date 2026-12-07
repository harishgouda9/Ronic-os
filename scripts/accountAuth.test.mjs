import assert from "node:assert/strict";
import test from "node:test";
import { classifySignup, parseAuthCallback, sessionCallbackAllowed } from "../src/services/accountAuth.ts";
import { atlassianApiHost, datadogApiHost } from "../src/kernel/vendorHosts.ts";

test("auth callback prefers a code, then tokens, then the provider error", () => {
  assert.deepEqual(parseAuthCallback("code=abc&sb_flow_id=flow1"), { kind: "code", code: "abc" });
  assert.deepEqual(parseAuthCallback("#access_token=a&refresh_token=r&type=recovery"), {
    kind: "session",
    accessToken: "a",
    refreshToken: "r",
    recovery: true,
  });
  assert.deepEqual(parseAuthCallback("error_description=The+sign-in+was+canceled"), {
    kind: "error",
    message: "The sign-in was canceled",
  });
  assert.deepEqual(parseAuthCallback(""), { kind: "empty" });
  assert.equal(parseAuthCallback("code=abc&error=access_denied").kind, "code");
});

test("signup tells a new user to confirm, and an existing email to sign in", () => {
  assert.deepEqual(classifySignup({ hasSession: false, identityCount: 1 }), { status: "confirm_email" });
  assert.deepEqual(classifySignup({ hasSession: true, identityCount: 1 }), { status: "signed_in" });
  assert.equal(classifySignup({ hasSession: false, identityCount: 0 }).status, "error");
  assert.equal(classifySignup({ errorMessage: "Password should be at least 6 characters", hasSession: false, identityCount: null }).status, "error");
});

test("provider checks stay on the vendor host", () => {
  assert.equal(atlassianApiHost("https://evil.example/atlassian.net"), null);
  assert.equal(atlassianApiHost("https://evil.example/?x=atlassian.net"), null);
  assert.equal(atlassianApiHost("mine.atlassian.net"), "mine.atlassian.net");
  assert.equal(atlassianApiHost("https://api.atlassian.com/me"), null);
  assert.equal(datadogApiHost("https://evil.example"), null);
  assert.equal(datadogApiHost("https://api.datadoghq.eu/api/v1/validate"), "api.datadoghq.eu");
  assert.equal(datadogApiHost(undefined), "api.datadoghq.com");
});

test("a token deep link is refused unless this app just sent a recovery email", () => {
  const now = 1_700_000_000_000;
  assert.equal(sessionCallbackAllowed(null, now), false);
  assert.equal(sessionCallbackAllowed(now - 1, now), false);
  assert.equal(sessionCallbackAllowed(now + 60_000, now), true);
});

test("confirm_email prompt is triggered when signup session is pending", () => {
  const result = classifySignup({ hasSession: false, identityCount: null });
  assert.equal(result.status, "confirm_email");
});
