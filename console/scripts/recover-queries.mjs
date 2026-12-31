// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { open, mkdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { readArchive } from "../lib/query-archive.ts";

async function input(path, max) {
  const handle = await open(path, "r");
  try {
    const stat = await handle.stat();
    if (!stat.isFile() || !stat.size || stat.size > max) throw Error();
    return new File([await handle.readFile()], "input");
  } finally {
    await handle.close();
  }
}

async function recover([file, key, directory, ...extra]) {
  const usage = "Usage: mise run recover-queries -- ARCHIVE KEY NEW_DIRECTORY";
  if (file === "--help" || file === "-h") {
    console.log(
      usage +
        "\nWrites numbered plaintext SQL files and index.json to a new folder. No SQL is executed.",
    );
    return;
  }
  if (!file || !key || !directory || extra.length) throw Error(usage);
  try {
    await import("age-encryption");
  } catch {
    throw Error(
      "Install the console dependencies before offline use with mise exec -- pnpm --dir console install --frozen-lockfile.",
    );
  }
  let entries;
  try {
    entries = await readArchive(
      await input(file, 1048576),
      await input(key, 16384),
    );
  } catch {
    throw Error(
      "Cannot unlock query library. Check the archive and private key files.",
    );
  }
  try {
    await mkdir(directory, { mode: 0o700 });
  } catch {
    throw Error(
      "Choose a new output directory in a writable location. Existing directories are never reused.",
    );
  }
  const write = (name, value) =>
    writeFile(join(directory, name), value, { mode: 0o600, flag: "wx" });
  const index = [];
  try {
    for (const { title, statement } of entries) {
      const name = String(index.length + 1).padStart(2, "0") + ".sql";
      await write(name, statement);
      index.push({ file: name, title });
    }
    await write("index.json", JSON.stringify(index, null, 2) + "\n");
  } catch {
    throw Error(
      "Incomplete export. Secure any plaintext files already written and retry in a new directory.",
    );
  }
  console.log(
    "Recovered " +
      entries.length +
      " SQL files and index.json. Keep these plaintext files private.",
  );
}
recover(process.argv.slice(2)).catch((e) => {
  console.error(e.message);
  process.exitCode = 1;
});
