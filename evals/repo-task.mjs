// Tasks made from real fixes: the agent gets a repository as it was before a fix, with the tests
// that came with the fix, and has to make them pass. evals/mine.mjs finds them.
//
//   repo     path of the repository
//   parent   commit the agent starts from
//   fix      commit that solved it
//   tests    files taken whole from the fix for the check
//   inline   Rust source files of which only the test module is taken from the fix
//   command  runs the tests, as a list
import { homedir } from "node:os";
import { basename, join } from "node:path";

/** Output of git in `repo`. */
export function git(repo, ...args) {
  const r = Bun.spawnSync(["git", "-C", repo, ...args]);
  if (!r.success) throw new Error(`git ${args[0]}: ${r.stderr}`);
  return r.stdout;
}

export const show = (repo, rev, path) => git(repo, "show", `${rev}:${path}`);

/** Where the test module at the end of a Rust file starts, or -1. */
export const testModule = (text) => text.search(/^#\[cfg\(test\)\]\n(#\[.*\]\n)*mod \w+ \{/m);

/** Write the files of `rev`, without any history. */
export async function unpack(repo, rev, dir) {
  // Dated now, not at the commit: cargo would take the shared build of another run for this one.
  await Bun.$`tar -x -m -C ${dir} < ${git(repo, "archive", rev)}`.quiet();
}

/** Builds are shared between runs, in a place the agent's sandbox can write to. */
export const buildEnv = (task) => ({ CARGO_TARGET_DIR: join(homedir(), ".cache/qwea-evals", basename(task.repo)), CARGO_NET_OFFLINE: "true", CARGO_TERM_COLOR: "never" });

/** Put the tests of the fix over the files in `dir`. */
export async function placeTests(task, dir) {
  for (const path of task.tests) await Bun.write(join(dir, path), show(task.repo, task.fix, path));
  for (const path of task.inline) {
    const file = Bun.file(join(dir, path));
    const theirs = show(task.repo, task.fix, path).toString();
    const ours = (await file.exists()) ? await file.text() : "";
    const at = testModule(ours);
    await Bun.write(file, (at < 0 ? ours + "\n" : ours.slice(0, at)) + theirs.slice(testModule(theirs)));
  }
}

/** Run the tests on what the agent left in `dir`; whatever it did to them is undone first. */
export async function judge(task, dir) {
  await placeTests(task, dir);
  const r = Bun.spawnSync(task.command, { cwd: dir, env: { ...process.env, ...buildEnv(task) }, timeout: 600000 });
  const out = `${r.stdout}\n${r.stderr}`;
  // The tests ran and at least one failed, as opposed to code that does not compile.
  const failed = /^test result: FAILED|^--- FAIL/m.test(out) && !/could not compile|\[build failed\]/.test(out);
  return { pass: r.success, failed, out };
}
