import { expect, test } from "bun:test";
import { rmSync } from "node:fs";
import { check, interval, isBroken, makeRepo, modelTime, signTest, summary, totals } from "./run.mjs";
import { tasks } from "./tasks.mjs";

test("sign test", () => {
  expect([signTest(0, 0), signTest(5, 5), signTest(6, 0), signTest(1, 7)]).toEqual([1, 1, 0.03125, 0.0703125]);
});

test("interval of equal values", () => {
  expect(interval([[1, 1], [1], [1]])).toEqual({ mean: 1, low: 1, high: 1 });
});

test("model time", () => {
  expect(modelTime({ input: 1480, output: 98 })).toBe(4);
});

test("totals of a session", () => {
  const session = [
    '{"role":"user"}',
    '{"ts":1,"event":"call","tokens":{"input":5,"cache_write_5m":1,"cache_write_1h":0,"cache_read":7,"output":2}}',
    '{"ts":2,"event":"tool_end","exit":1,"bytes":9}',
    // A sub-agent.
    '{"ts":3,"event":"tool_end","tokens":{"input":9,"cache_write_5m":0,"cache_write_1h":0,"cache_read":0,"output":0}}',
    '{"ts":4,"event":"turn_end","error":"stopped after 100 model calls"}',
  ].join("\n");
  expect(totals(session)).toEqual({ calls: 1, input: 15, cached: 7, output: 2, failedCommands: 1, failedBytes: 9, compactions: 0, profile: null, error: "stopped after 100 model calls" });
});

test.each([
  [0, null, false, true],
  [0, null, true, false],
  [3, null, false, false],
  [3, "api_error (503): busy", false, true],
  [3, "stopped after 100 model calls", false, false],
  [3, "bad (400): too long", false, false],
  [3, "rate (429): slow", false, true],
])("%d calls, error %p, late %p: broken %p", (calls, error, late, broken) => {
  expect(isBroken({ calls, error, late })).toBe(broken);
});

test("a summary counts tasks, not runs", () => {
  const row = (task, rep, arm, pass) => ({ task, rep, arm, pass, ms: 1000, calls: 1, input: 10, cached: 0, output: 1, broken: false });
  const rows = ["t", "u", "v", "w"].flatMap((task, j) => [0, 1, 2].flatMap((rep) => [row(task, rep, "a", j > 1), row(task, rep, "b", true)]));
  expect(summary(rows)).toContain("B passed more often in 2 tasks, A in 0 (sign test p = 0.50)");
});

test("task names differ", () => {
  expect(new Set(tasks.map((t) => t.name)).size).toBe(tasks.length);
});

test.each(tasks)("$name does not pass untouched", async (task) => {
  const { dir, repo } = await makeRepo(task);
  try {
    expect((await check(task, repo)).pass).toBe(false);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
