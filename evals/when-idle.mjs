#!/usr/bin/env bun
// Run a command only while nobody uses the computer.
//
//   bun evals/when-idle.mjs [--minutes 15] -- <command> [<argument>...]
//
// It starts the command after that long without input, ends it when somebody is back, and starts
// it again the next time, until it ends by itself. So the command must go on where it stopped, as
// evals/run.mjs does. Needs a Wayland session and `swayidle`. A video that keeps the screen on
// counts as use.
const all = process.argv.slice(2);
const own = all[0] === "--minutes" ? 2 : 0;
const seconds = 60 * (own ? Number(all[1]) : 15);
// Bun drops a `--` that comes first.
const command = all.slice(all[own] === "--" ? own + 1 : own);
if (!command.length || command[0].startsWith("-") || !(seconds > 0)) {
  console.error("usage: bun evals/when-idle.mjs [--minutes 15] -- <command>");
  process.exit(2);
}

const say = (what) => console.log(`${new Date().toTimeString().slice(0, 8)} ${what}`);
const watcher = Bun.spawn(["swayidle", "timeout", String(Math.ceil(seconds)), "echo idle", "resume", "echo back"], { stdout: "pipe", stderr: "inherit" });
let child = null;

let stopping = null;

/** End the command and what it started. */
function stop() {
  if (!child) return stopping;
  const { pid, exited } = child;
  child = null;
  const signal = (s) => { try { process.kill(-pid, s); } catch { /* it has ended */ } };
  signal("SIGTERM");
  stopping = Promise.race([exited, Bun.sleep(5000)]).then(() => signal("SIGKILL"));
  return stopping;
}

async function leave(code) {
  await stop();
  watcher.kill();
  process.exit(code);
}
for (const s of ["SIGINT", "SIGTERM", "SIGHUP"]) process.on(s, () => leave(1));

function start() {
  // A group of its own, so that all of it can be ended.
  const started = Bun.spawn(command, { stdio: ["ignore", "inherit", "inherit"], detached: true });
  child = started;
  started.exited.then((code) => { if (child === started) leave(code); });
}

say(`waiting for ${seconds / 60} min without input`);
let rest = "";
for await (const chunk of watcher.stdout.pipeThrough(new TextDecoderStream())) {
  const lines = (rest + chunk).split("\n");
  rest = lines.pop();
  for (const line of lines) {
    if (line === "idle" && !child) {
      say("nobody here: starting");
      start();
    } else if (line === "back" && child) {
      say("somebody is back: stopping");
      await stop();
    }
  }
}
console.error("swayidle ended: is this a Wayland session?");
await leave(1);
