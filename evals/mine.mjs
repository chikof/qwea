#!/usr/bin/env bun
// Find tasks for evals/run.mjs in the history of repositories.
//
//   bun evals/mine.mjs --out <tasks.json> [--max 5] [--try 25] <repository>...
//
// Takes small fixes in Rust and Go that came with tests. A fix becomes a task when its tests
// compile and fail on the code before it, and pass with it. Runs the tests of the repositories, outside any sandbox. The tasks name
// commits by hash, so the file is only useful on this machine; keep it out of the repository.
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { git, judge, show, testModule, unpack } from "./repo-task.mjs";

const isTest = (p) => /_test\.go$|(^|\/)tests\/.*\.rs$/.test(p);
const isSource = (p) => /\.(rs|go)$/.test(p) && !isTest(p);

/** The cargo package the file at `path` belongs to, or null. */
function packageOf(repo, rev, path) {
  for (let d = dirname(path); ; d = dirname(d)) {
    try {
      const name = /^\[package\][^[]*?^name\s*=\s*"([^"]+)"/ms.exec(show(repo, rev, join(d, "Cargo.toml")).toString());
      if (name) return name[1];
    } catch {
      // No Cargo.toml here.
    }
    if (d === ".") return null;
  }
}

/** Fixes of `repo` that could become tasks, newest first. */
function* candidates(repo) {
  const log = git(repo, "log", "--no-merges", "-n", "1500", "--format=%x01%H%x02%P%x02%s%x02%b%x02", "--numstat").toString();
  for (const entry of log.split("\x01").slice(1)) {
    const [fix, parent, subject, body, stat] = entry.split("\x02");
    if (!/^fix\b/i.test(subject) || !parent) continue;
    const files = stat.trim().split("\n").filter(Boolean).map((l) => l.split("\t"));
    // Renamed, binary, or a dependency that may be missing here.
    if (files.some(([n, , p]) => n === "-" || p.includes("=>") || /Cargo\.(toml|lock)$|go\.(mod|sum)$/.test(p))) continue;
    const source = files.filter(([, , p]) => isSource(p)).map(([, , p]) => p);
    const tests = files.filter(([, , p]) => isTest(p)).map(([, , p]) => p);
    if (!source.length || source.length > 4) continue;
    const at = (rev, p) => { try { return show(repo, rev, p).toString(); } catch { return ""; } };
    // A deleted test cannot be taken from the fix.
    if (tests.some((p) => !at(fix, p))) continue;
    const inline = [];
    let changed = false;
    for (const p of source) {
      const [before, after] = [at(parent, p), at(fix, p)];
      const [i, j] = [testModule(before), testModule(after)];
      if (j >= 0 && before.slice(i < 0 ? before.length : i) !== after.slice(j)) inline.push(p);
      changed ||= before.slice(0, i < 0 ? undefined : i) !== after.slice(0, j < 0 ? undefined : j);
    }
    if (!changed || !(tests.length + inline.length)) continue;
    let command;
    if (source[0].endsWith(".go")) {
      command = ["go", "test", ...new Set([...tests, ...source].map((p) => `./${dirname(p)}`))];
    } else {
      const names = new Set([...tests, ...inline].map((p) => packageOf(repo, fix, p)));
      if (names.has(null)) continue;
      command = ["cargo", "test", "--no-fail-fast", ...[...names].flatMap((n) => ["-p", n])];
    }
    const text = [subject.replace(/^fix(\([^)]*\))?!?:\s*/i, ""), body.replace(/^(refs|closes|fixes|co-authored-by|signed-off-by)\b.*$/gim, "").trim()].filter(Boolean).join("\n\n");
    yield {
      name: `${basename(repo)}-${fix.slice(0, 7)}`,
      repo, parent, fix, tests, inline, command,
      prompt: `Some tests of \`${command.join(" ")}\` fail in this repository. This is what should hold:\n\n${text}\n\nMake the tests pass by fixing the code. Do not change the tests.`,
    };
  }
}

async function at(task, rev) {
  const dir = mkdtempSync(join(tmpdir(), "qwea-mine-"));
  try {
    await unpack(task.repo, rev, dir);
    return await judge(task, dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

const args = process.argv.slice(2);
const opt = (n, d) => {
  const i = args.indexOf(`--${n}`);
  return i < 0 ? d : args.splice(i, 2)[1];
};
const [out, max, tries] = [opt("out"), Number(opt("max", 5)), Number(opt("try", 25))];
if (!out || !args.length) throw new Error("usage: mine.mjs --out <tasks.json> [--max 5] [--try 25] <repository>...");
const found = (await Bun.file(out).exists()) ? await Bun.file(out).json() : [];
for (const repo of args.map((r) => resolve(r))) {
  let [n, tried] = [found.filter((t) => t.repo === repo).length, 0];
  for (const task of candidates(repo)) {
    if (n >= max || tried >= tries) break;
    if (found.some((t) => t.name === task.name)) continue;
    tried++;
    const before = await at(task, task.parent);
    const why = before.pass ? "tests pass before the fix" : !before.failed ? "tests do not run before the fix" : (await at(task, task.fix)).pass ? null : "tests fail with the fix";
    console.log(`${why ? "no " : "yes"} ${task.name} ${why ?? task.prompt.split("\n")[2].slice(0, 90)}`);
    if (why) continue;
    n++;
    found.push(task);
    await Bun.write(out, JSON.stringify(found, null, 1));
  }
}
console.log(`${found.length} tasks in ${out}`);
