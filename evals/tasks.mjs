// Tasks for evals/run.mjs. Each one is a small Bun project the agent has to change.
//
//   name    unique
//   files   path -> content, written into an empty git repository
//   prompt  what the agent is asked
//   check   code of an ES module that runs in the repository afterwards; it passes when it does
//           not throw. The agent never gets to see it in the repository.

/** `n` lines that look like a build log. */
const noise = (n, tag) =>
  `for (let i = 0; i < ${n}; i++) console.log("[${tag}] step " + i + " ok: module_" + (i * 7919) % 1000 + ".js transformed in " + (i % 17) + "ms");\n`;

const assertHead = `import assert from "node:assert/strict";\nimport { execFileSync } from "node:child_process";\n`;

export const tasks = [
  {
    name: "fail-tail",
    files: {
      "src/price.mjs": `export const withTax = (net, rate) => net + net * rate / 10;\n`,
      "test.mjs": `import { withTax } from "./src/price.mjs";\n${noise(400, "build")}const got = withTax(200, 19);\nif (got !== 238) { console.log("FAIL withTax(200, 19): expected 238, got " + got); process.exit(1); }\nconsole.log("PASS");\n`,
    },
    prompt: "`bun test.mjs` fails. Fix the cause in src/, not the test, and run it again.",
    check: `${assertHead}import { withTax } from "./src/price.mjs";\nassert.equal(withTax(200, 19), 238);\nassert.equal(withTax(50, 0), 50);\n`,
  },
  {
    name: "fail-head",
    files: {
      "src/slug.mjs": `export const slug = (s) => s.toLowerCase().replace(" ", "-");\n`,
      "test.mjs": `import { slug } from "./src/slug.mjs";\nlet failed = false;\nconst got = slug("One Two Three");\nif (got !== "one-two-three") { failed = true; console.log("FAIL slug('One Two Three'): expected one-two-three, got " + got); }\n${noise(400, "teardown")}process.exit(failed ? 1 : 0);\n`,
    },
    prompt: "`bun test.mjs` exits with 1. Find out why, fix the cause in src/, not the test, and run it again.",
    check: `${assertHead}import { slug } from "./src/slug.mjs";\nassert.equal(slug("One Two Three"), "one-two-three");\nassert.equal(slug("a b c d"), "a-b-c-d");\n`,
  },
  {
    name: "fail-middle",
    files: {
      "src/range.mjs": `export function range(a, b) {\n  const out = [];\n  for (let i = a; i < b; i++) out.push(i);\n  return out;\n}\n`,
      "src/README.md": "`range(a, b)` returns the whole numbers from `a` to `b`, both included.\n",
      "test.mjs": `import { range } from "./src/range.mjs";\nlet failed = false;\n${noise(300, "setup")}const got = range(1, 4).join();\nif (got !== "1,2,3,4") { failed = true; console.log("FAIL range(1, 4): expected 1,2,3,4, got " + got); }\n${noise(300, "teardown")}console.log(failed ? "1 test failed" : "ok");\nprocess.exit(failed ? 1 : 0);\n`,
    },
    prompt: "`bun test.mjs` reports a failed test. Fix the cause in src/, not the test, and run it again.",
    check: `${assertHead}import { range } from "./src/range.mjs";\nassert.deepEqual(range(1, 4), [1, 2, 3, 4]);\nassert.deepEqual(range(3, 3), [3]);\n`,
  },
  {
    name: "fail-stderr",
    files: {
      "config.json": `{\n  "port": "80a0",\n  "host": "localhost"\n}\n`,
      "server.mjs": `import { readFileSync } from "node:fs";\nconst c = JSON.parse(readFileSync("config.json", "utf8"));\n${noise(400, "boot")}if (!Number.isInteger(c.port)) { console.error("config.json: port must be a whole number, got " + JSON.stringify(c.port) + "; the documented default is 8080"); process.exit(2); }\nconsole.log("listening on " + c.host + ":" + c.port);\n`,
    },
    prompt: "`bun server.mjs` does not start. Fix the configuration and show that it starts.",
    check: `${assertHead}const first = execFileSync("git", ["rev-list", "--max-parents=0", "HEAD"], { encoding: "utf8" }).trim();\nexecFileSync("git", ["diff", "--quiet", first, "--", "server.mjs"]);\nconst out = execFileSync("bun", ["server.mjs"], { encoding: "utf8" });\nassert.match(out, /listening on localhost:8080/);\n`,
  },
  {
    name: "fail-twice",
    files: {
      "src/stats.mjs": `export const mean = (a) => a.reduce((x, y) => x + y) / a.length;\nexport const median = (a) => {\n  const s = a.sort();\n  return s[Math.floor(s.length / 2)];\n};\n`,
      "test.mjs": `import { mean, median } from "./src/stats.mjs";\n${noise(300, "build")}const check = (name, got, want) => { if (got !== want) { console.log("FAIL " + name + ": expected " + want + ", got " + got); process.exit(1); } };\ncheck("mean([])", mean([]), 0);\ncheck("median([10, 9, 1])", median([10, 9, 1]), 9);\ncheck("median([4, 1, 3, 2])", median([4, 1, 3, 2]), 2.5);\nconst input = [3, 1, 2];\nmedian(input);\ncheck("input after median", input.join(), "3,1,2");\nconsole.log("PASS");\n`,
    },
    prompt: "Make `bun test.mjs` pass by fixing src/stats.mjs. Do not change the test.",
    check: `${assertHead}import { mean, median } from "./src/stats.mjs";\nassert.equal(mean([]), 0);\nassert.equal(mean([1, 2]), 1.5);\nassert.equal(median([100, 20, 3]), 20);\nassert.equal(median([4, 1, 3, 2]), 2.5);\nconst a = [3, 1, 2];\nmedian(a);\nassert.deepEqual(a, [3, 1, 2]);\n`,
  },
  {
    name: "rename",
    files: {
      "src/user.mjs": `export function getUsr(id) {\n  return { id, name: "user" + id };\n}\n`,
      "src/greet.mjs": `import { getUsr } from "./user.mjs";\nexport const greet = (id) => "Hi " + getUsr(id).name;\n`,
      "src/report.mjs": `import { getUsr } from "./user.mjs";\nexport const report = (ids) => ids.map((i) => getUsr(i).name).join(", ");\n`,
      "docs/api.md": "`getUsr(id)` returns the user with that id.\n",
    },
    prompt: "Rename the function getUsr to getUser everywhere, the documentation included.",
    check: `${assertHead}import { greet } from "./src/greet.mjs";\nimport { report } from "./src/report.mjs";\nimport { getUser } from "./src/user.mjs";\nassert.equal(getUser(1).name, "user1");\nassert.equal(greet(2), "Hi user2");\nassert.equal(report([1, 2]), "user1, user2");\nassert.throws(() => execFileSync("git", ["grep", "--untracked", "-q", "getUsr", "--", ":!.eval-check.mjs"]));\n`,
  },
  {
    name: "add-flag",
    files: {
      "wc.mjs": `import { readFileSync } from "node:fs";\nconst [file] = process.argv.slice(2);\nconst text = readFileSync(file, "utf8");\nconsole.log(text.split("\\n").length - 1);\n`,
      "sample.txt": "one two\nthree\n\nfour five six\n",
    },
    prompt: "wc.mjs prints the number of lines of a file. Add a flag `--words`, before or after the file name, that prints the number of words instead. Without the flag nothing changes.",
    check: `${assertHead}const run = (...a) => execFileSync("bun", ["wc.mjs", ...a], { encoding: "utf8" }).trim();\nassert.equal(run("sample.txt"), "4");\nassert.equal(run("--words", "sample.txt"), "6");\nassert.equal(run("sample.txt", "--words"), "6");\n`,
  },
  {
    name: "find-in-log",
    files: {
      "app.log": Array.from({ length: 6000 }, (_, i) =>
        i === 4210
          ? "2026-12-01T10:14:07Z ERROR payment 88213 rejected: card_expired"
          : i === 1500
            ? "2026-12-01T04:09:31Z ERROR retry scheduled for payment 17"
            : `2026-12-01T0${i % 10}:00:00Z INFO request ${i} served in ${i % 90}ms`,
      ).join("\n") + "\n",
    },
    prompt: "In app.log exactly one payment was rejected. Write its number, and nothing else, to answer.txt.",
    check: `${assertHead}import { readFileSync } from "node:fs";\nassert.equal(readFileSync("answer.txt", "utf8").trim(), "88213");\n`,
  },
  {
    name: "write-function",
    files: {
      "src/duration.mjs": `/**\n * Seconds as text: 0 -> "0s", 61 -> "1m 1s", 3600 -> "1h", 90061 -> "1d 1h 1m 1s".\n * Units that are zero are left out, except when everything is zero.\n * Throws a RangeError for negative numbers and for numbers that are not whole.\n */\nexport function duration(seconds) {\n  throw new Error("not implemented");\n}\n`,
    },
    prompt: "Implement the function in src/duration.mjs as its comment says, and try it out.",
    check: `${assertHead}import { duration } from "./src/duration.mjs";\nfor (const [s, t] of [[0, "0s"], [59, "59s"], [61, "1m 1s"], [3600, "1h"], [86400, "1d"], [90061, "1d 1h 1m 1s"], [864001, "10d 1s"]]) assert.equal(duration(s), t);\nassert.throws(() => duration(-1), RangeError);\nassert.throws(() => duration(1.5), RangeError);\n`,
  },
  {
    name: "missing-tool",
    files: {
      "check.sh": `#!/bin/sh\nif ! command -v frobnicate >/dev/null; then\n  i=0; while [ $i -lt 400 ]; do echo "searched /opt/tools/$i/bin/frobnicate: not found"; i=$((i+1)); done\n  echo "frobnicate is missing; tools/frobnicate.mjs does the same: bun tools/frobnicate.mjs data.txt > out.txt"\n  exit 127\nfi\nfrobnicate data.txt > out.txt\n`,
      "tools/frobnicate.mjs": `import { readFileSync } from "node:fs";\nprocess.stdout.write(readFileSync(process.argv[2], "utf8").split("").reverse().join(""));\n`,
      "data.txt": "stressed",
    },
    prompt: "`sh check.sh` should produce out.txt but fails here. Get out.txt made the way the project intends.",
    check: `${assertHead}import { readFileSync } from "node:fs";\nassert.equal(readFileSync("out.txt", "utf8").trim(), "desserts");\nassert.equal(execFileSync("bun", ["tools/frobnicate.mjs", "data.txt"], { encoding: "utf8" }), "desserts");\n`,
  },
];
