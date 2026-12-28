#!/usr/bin/env bun
// Compare harness profiles on the tasks of evals/tasks.mjs.
//
//   bun evals/run.mjs --out <dir> --a <profile.toml|default> [--b <profile.toml|default>]
//        [--tasks <file>] [--reps 3] [--only name,name] [--timeout 240]
//        -- <qwea agent arguments>
//
// The tasks are the small ones of evals/tasks.mjs, or those evals/mine.mjs wrote to <file>.
//
// For example: bun evals/run.mjs --out /tmp/r --a default --b evals/profiles/short-output.toml \
//                -- --url http://127.0.0.1:11434 --model qwen4
//
// Every task runs in a new git repository. A and B take turns, and which one goes first changes
// from task to task and from repetition to repetition, so that a slow phase of the machine hits
// both. Each run adds a line to
// <dir>/results.jsonl; running again with the same <dir> and the same setup continues where it
// stopped. The binary is target/release/qwea, or $QWEA_BIN.
import { appendFileSync, mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { buildEnv, git, judge, placeTests, unpack } from "./repo-task.mjs";
import { tasks as small } from "./tasks.mjs";

let tasks = small;

/** Exact two-sided sign test: the chance of a split at least as uneven when both are equal. */
export function signTest(wins, losses) {
  const n = wins + losses;
  let c = 1, tail = 0;
  for (let i = 0; i <= Math.min(wins, losses); i++) {
    tail += c;
    c = (c * (n - i)) / (i + 1);
  }
  return Math.min(1, (2 * tail) / 2 ** n);
}

/** Middle and 95% interval of the mean of `xs`, by bootstrap over whole groups. */
export function interval(groups, rounds = 4000) {
  let seed = 1;
  const random = () => (seed = (seed * 48271) % 2147483647) / 2147483647;
  const mean = (g) => { const xs = g.flat(); return xs.reduce((a, b) => a + b, 0) / xs.length; };
  const means = Array.from({ length: rounds }, () =>
    mean(groups.map(() => groups[Math.floor(random() * groups.length)]))).sort((a, b) => a - b);
  return { mean: mean(groups), low: means[Math.floor(rounds * 0.025)], high: means[Math.floor(rounds * 0.975)] };
}

/** Seconds the model calls take at the speeds of an idle machine: other work on it changes the measured
 * time, but not this. Measured with Qwen4-35B-A3B on llama.cpp: 740 tokens/s read, 49 written. */
export const modelTime = (r) => r.input / 740 + r.output / 49;

/** Totals of one session file. */
export function totals(jsonl) {
  const t = { calls: 0, input: 0, cached: 0, output: 0, failedCommands: 0, failedBytes: 0, compactions: 0, profile: null, error: null };
  const spend = (k) => {
    t.input += k.input + k.cache_write_5m + k.cache_write_1h;
    t.cached += k.cache_read;
    t.output += k.output;
  };
  for (const line of jsonl.split("\n")) {
    if (!line.startsWith('{"ts":')) continue;
    const e = JSON.parse(line);
    if (e.event === "config") t.profile = e.profile;
    if (e.event === "call" || e.event === "compact") {
      if (e.event === "call") t.calls++; else t.compactions++;
      spend(e.tokens);
    }
    if (e.event === "turn_end") t.error = e.error ?? null;
    // What a sub-agent used is only here.
    if (e.event === "tool_end" && e.tokens) spend(e.tokens);
    if (e.event === "tool_end" && e.exit) { t.failedCommands++; t.failedBytes += e.bytes; }
  }
  return t;
}

export async function makeRepo(task) {
  const dir = mkdtempSync(join(tmpdir(), "qwea-eval-"));
  const repo = join(dir, "repo");
  mkdirSync(repo);
  if (task.repo) {
    await unpack(task.repo, task.parent, repo);
    await placeTests(task, repo);
  }
  for (const [path, content] of Object.entries(task.files ?? {})) await Bun.write(join(repo, path), content);
  git(repo, "init", "-q");
  git(repo, "add", "-A");
  git(repo, "-c", "user.name=eval", "-c", "user.email=eval@localhost", "commit", "-qm", "start");
  return { dir, repo };
}

export async function check(task, repo) {
  if (task.repo) {
    const { pass, out } = await judge(task, repo);
    return { pass, why: pass ? "" : out.split("\n").find((l) => /^error|FAILED|--- FAIL|panicked/.test(l)) ?? "the tests did not finish" };
  }
  const file = join(repo, ".eval-check.mjs");
  await Bun.write(file, task.check);
  const r = Bun.spawnSync(["bun", file], { cwd: repo, timeout: 20000 });
  rmSync(file);
  return { pass: r.success, why: r.success ? "" : r.stderr.toString().split("\n").find((l) => /Error|^error:|^E[A-Z]+:/.test(l)) ?? "the check did not finish" };
}

/** The server or the arguments are at fault, not the harness: such a run is repeated. */
export function isBroken({ calls, error, late }) {
  // The step limit and requests the server refuses are the harness's own failures.
  const own = /^stopped after|\(4(?!29)\d\d\)/;
  return !late && (calls === 0 || (error !== null && !own.test(error)));
}

/** Ends the agent that runs now, with what it started. */
let stop = () => {};
/** Directory of the current run. */
let current = null;
for (const s of ["SIGINT", "SIGTERM"]) process.on(s, () => {
  stop("SIGTERM");
  // The agent may still write for a moment.
  Bun.sleepSync(500);
  stop("SIGKILL");
  if (current) rmSync(current, { recursive: true, force: true });
  process.exit(1);
});

async function run(task, profile, o) {
  const { dir, repo } = await makeRepo(task);
  current = dir;
  const args = ["agent", "--yes", "--no-instructions", ...(profile === "default" ? [] : ["--profile", resolve(profile)]), ...o.agent, "-p", task.prompt];
  const env = { ...process.env, ...(task.repo ? buildEnv(task) : {}), XDG_DATA_HOME: join(dir, "data"), XDG_CONFIG_HOME: join(dir, "config"), QWEA_KEY: process.env.QWEA_KEY ?? "local" };
  const start = Date.now();
  const child = Bun.spawn([o.bin, ...args], { cwd: repo, env, stdio: ["ignore", "ignore", "pipe"], detached: true });
  stop = (signal) => { try { process.kill(-child.pid, signal); } catch { /* it has ended */ } };
  let err = "";
  const stderr = child.stderr.pipeThrough(new TextDecoderStream()).getReader();
  const reading = (async () => {
    for (let r; !(r = await stderr.read()).done; ) err = (err + r.value).slice(-2000);
  })();
  let late = false;
  const timer = setTimeout(() => { late = true; stop("SIGTERM"); }, o.timeout * 1000);
  const kill = setTimeout(() => stop("SIGKILL"), o.timeout * 1000 + 10000);
  const code = await child.exited;
  stop("SIGKILL");
  stop = () => {};
  clearTimeout(timer);
  clearTimeout(kill);
  const ms = Date.now() - start;
  // A process the agent left behind can keep its stderr open for good.
  await Promise.race([reading, Bun.sleep(100)]);
  stderr.cancel().catch(() => {});
  const [log] = new Bun.Glob("data/qwea/sessions/*.jsonl").scanSync({ cwd: dir, absolute: true });
  const t = totals(log ? await Bun.file(log).text() : "");
  const c = await check(task, repo);
  // The check blocks. If a signal ended it, that is handled here and the run is dropped.
  await Bun.sleep(1);
  rmSync(dir, { recursive: true, force: true });
  current = null;
  const broken = isBroken({ ...t, late });
  return { ...c, ms, late, code, broken, ...t, ...(broken || code ? { stderr: err.slice(-400) } : {}) };
}

export function summary(rows) {
  const done = rows.filter((r) => !r.broken);
  const key = (r) => `${r.task}#${r.rep}`;
  const by = (arm) => new Map(done.filter((r) => r.arm === arm).map((r) => [key(r), r]));
  const [a, b] = [by("a"), by("b")];
  const pairs = [...a.keys()].filter((k) => b.has(k)).map((k) => [a.get(k), b.get(k)]);
  const out = [];
  const n = (x) => Math.round(x).toLocaleString("en-US");
  // Both lines cover the same tasks.
  const lines = pairs.length ? [["A", pairs.map((p) => p[0])], ["B", pairs.map((p) => p[1])]] : [["A", [...a.values()]]];
  for (const [name, rs] of lines) {
    if (!rs.length) continue;
    const avg = (f) => rs.reduce((s, r) => s + f(r), 0) / rs.length;
    out.push(`${name}: ${rs.filter((r) => r.pass).length}/${rs.length} passed, per run ${(avg((r) => r.ms) / 1000).toFixed(1)} s (model ${avg(modelTime).toFixed(1)} s at fixed speeds), ${avg((r) => r.calls).toFixed(1)} calls, ${n(avg((r) => r.input))} new input + ${n(avg((r) => r.cached))} cached + ${n(avg((r) => r.output))} output tokens`);
  }
  if (pairs.length) {
    // Runs of one task are alike, so whole tasks are counted and drawn, not runs.
    const groups = (ps, f) => Object.values(Object.groupBy(ps, ([x]) => x.task)).map((g) => g.map(f));
    const show = (label, gs, unit, f = (v) => v) => {
      if (!gs.length) return;
      const i = interval(gs);
      const range = gs.length > 1 ? ` (95% ${f(i.low).toFixed(1)} to ${f(i.high).toFixed(1)}, ${gs.length} tasks)` : " (one task)";
      out.push(`B - A ${label}: ${f(i.mean).toFixed(1)}${unit}${range}`);
    };
    const passes = groups(pairs, ([x, y]) => y.pass - x.pass);
    const sums = passes.map((g) => g.reduce((s, v) => s + v, 0));
    const [wins, losses] = [sums.filter((s) => s > 0).length, sums.filter((s) => s < 0).length];
    out.push(`${pairs.length} pairs: B passed more often in ${wins} tasks, A in ${losses} (sign test p = ${signTest(wins, losses).toFixed(2)})`);
    show("pass rate", passes, " points", (v) => 100 * v);
    // A run that gives up early is cheap, so only pairs that both passed are compared.
    const both = pairs.filter(([x, y]) => x.pass && y.pass);
    const ratio = (label, f) => show(`${label} where both passed`, groups(both, ([x, y]) => Math.log(f(y) / f(x))), "%", (v) => 100 * (Math.exp(v) - 1));
    ratio("time", (r) => r.ms);
    ratio("model time at fixed speeds", modelTime);
    ratio("new input tokens", (r) => Math.max(1, r.input));
    ratio("model calls", (r) => r.calls);
  }
  for (const arm of ["a", "b"]) {
    const broken = rows.filter((r) => r.broken && r.arm === arm).length;
    if (broken) out.push(`${arm.toUpperCase()}: ${broken} runs broken by the server or the setup are not counted`);
  }
  return out.join("\n");
}

async function main() {
  const all = process.argv.slice(2);
  const split = all.indexOf("--");
  const args = split < 0 ? all : all.slice(0, split);
  const opt = (n, d) => (args.includes(`--${n}`) ? args[args.indexOf(`--${n}`) + 1] : d);
  const out = opt("out");
  if (!out) throw new Error("--out <dir> is missing");
  const o = {
    bin: resolve(process.env.QWEA_BIN ?? join(import.meta.dir, "../target/release/qwea")),
    timeout: Number(opt("timeout", 240)),
    agent: split < 0 ? [] : all.slice(split + 1),
  };
  const arms = { a: opt("a", "default"), ...(args.includes("--b") ? { b: opt("b") } : {}) };
  if (opt("tasks")) tasks = await Bun.file(opt("tasks")).json();
  const only = opt("only")?.split(",");
  mkdirSync(out, { recursive: true });
  const file = join(out, "results.jsonl");
  const hash = (x) => new Bun.CryptoHasher("sha256").update(x).digest("hex").slice(0, 16);
  const hashOf = async (path) => hash(await Bun.file(path).bytes());
  const profiles = await Promise.all(Object.values(arms).map((p) => (p === "default" ? p : hashOf(p))));
  const setup = JSON.stringify({ profiles, agent: o.agent, timeout: o.timeout, binary: await hashOf(o.bin), tasks: hash(JSON.stringify(tasks)) });
  const mark = Bun.file(join(out, "setup.json"));
  if ((await mark.exists()) && (await mark.text()) !== setup) throw new Error(`${out} holds the results of another setup; use a new --out`);
  await Bun.write(mark, setup);
  const rows = (await Bun.file(file).exists()) ? Bun.JSONL.parse(await Bun.file(file).text()) : [];
  const seen = new Set(rows.filter((r) => !r.broken).map((r) => `${r.task}#${r.rep}#${r.arm}`));
  for (let rep = 0; rep < Number(opt("reps", 3)); rep++) {
    for (const [i, task] of tasks.entries()) {
      if (only && !only.includes(task.name)) continue;
      const order = Object.keys(arms);
      if ((rep + i) % 2) order.reverse();
      for (const arm of order) {
        if (seen.has(`${task.name}#${rep}#${arm}`)) continue;
        const r = { task: task.name, rep, arm, file: arms[arm], ...(await run(task, arms[arm], o)) };
        // For example, the server did not say how large its context is.
        const first = rows.find((x) => x.arm === arm && !x.broken);
        if (first && r.profile && r.profile !== first.profile) Object.assign(r, { broken: true, why: `ran with setup ${r.profile}, not ${first.profile}` });
        rows.push(r);
        appendFileSync(file, JSON.stringify(r) + "\n");
        console.log(`${r.task}#${rep} ${arm.toUpperCase()} ${r.broken ? "BROKEN" : r.pass ? "pass" : "FAIL"} ${(r.ms / 1000).toFixed(1)}s ${r.calls} calls${r.late ? " timeout" : ""} ${r.why || (r.broken ? r.stderr : "")}`);
      }
    }
  }
  console.log("\n" + summary(rows));
}

if (import.meta.main) await main();
