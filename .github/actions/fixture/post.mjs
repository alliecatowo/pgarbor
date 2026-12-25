import { basename, dirname, resolve } from "node:path";
import { rm } from "node:fs/promises";
const folder = process.env.STATE_folder;
if (folder) {
  if (
    dirname(folder) !== resolve(process.env.RUNNER_TEMP) ||
    !/^pgarbor-ci-[a-zA-Z0-9]{6}$/.test(basename(folder))
  )
    throw Error("Unexpected PGArbor temporary folder");
  await rm(folder, { recursive: true, force: true });
}
