import assert from "node:assert/strict";
import test from "node:test";
import { formatLatency, isDue, parseSchedule } from "../src/kernel/workspaceChrome.ts";

test("latency is shown in seconds and minutes", () => {
  assert.equal(formatLatency(38164), "38s");
  assert.equal(formatLatency(64000), "1m 4s");
  assert.equal(formatLatency(120000), "2m");
  assert.equal(formatLatency(400), "<1s");
});

test("weekday and one-shot schedules parse", () => {
  const weekdays = parseSchedule("dow 08:00 1,2,3,4,5");
  assert.equal(weekdays?.label, "Weekdays at 8:00 AM");
  assert.equal(parseSchedule("dow 08:00 1")?.label, "Mon at 8:00 AM");
  assert.equal(parseSchedule("once 2h")?.label, "Once in 2 hours");
  assert.equal(parseSchedule("once 30m")?.label, "Once in 30 minutes");
  assert.equal(parseSchedule("whenever"), null);
  const once = parseSchedule("once 30m");
  assert.ok(once);
  assert.equal(isDue(once, 1_000, 0, 1_000 + 29 * 60_000), false);
  assert.equal(isDue(once, 1_000, 0, 1_000 + 30 * 60_000), true);
  assert.equal(isDue(once, 1_000, 1_000 + 10 * 60_000, 1_000 + 30 * 60_000), true);
  assert.equal(isDue(once, 1_000, 1_000 + 30 * 60_000, 1_000 + 90 * 60_000), false);
});
