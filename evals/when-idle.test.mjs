import { expect, test } from "bun:test";
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

test("the command runs only while nobody is there, until it ends by itself", async () => {
  const dir = mkdtempSync(join(tmpdir(), "qwea-idle-"));
  const log = join(dir, "log");
  // Somebody is away twice.
  writeFileSync(join(dir, "swayidle"), `#!/bin/sh\necho idle; until [ -s ${log} ]; do sleep 0.05; done; sleep 0.3; echo back; sleep 0.5; echo idle; exec sleep 30\n`);
  // The first time it takes too long, together with what it started; the second time it ends.
  writeFileSync(join(dir, "job"), `#!/bin/sh\necho start >> ${log}\n[ $(grep -c start ${log}) = 2 ] && exit 7\n(sleep 1.6; echo late >> ${log}) &\nwait\necho late >> ${log}\n`);
  for (const f of ["swayidle", "job"]) chmodSync(join(dir, f), 0o755);
  const run = Bun.spawn(["bun", join(import.meta.dir, "when-idle.mjs"), "--", join(dir, "job")], {
    env: { ...process.env, PATH: `${dir}:${process.env.PATH}` }, stdout: "pipe", stderr: "pipe",
  });
  expect(await run.exited).toBe(7);
  await Bun.sleep(1200);
  expect(readFileSync(log, "utf8")).toBe("start\nstart\n");
  rmSync(dir, { recursive: true });
});
