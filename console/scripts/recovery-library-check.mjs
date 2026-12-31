// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { expect } from "@playwright/test";
import {
  Encrypter,
  generateIdentity,
  identityToRecipient,
} from "age-encryption";
import { mkdtemp, readFile, writeFile, stat, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
const queries = [
  {
    title: "../draft.sql",
    statement: "-- café 🌲\nSELECT id + 10 AS shifted FROM recovery_test;\n",
  },
  {
    title: "Update draft",
    statement: "UPDATE recovery_test SET id=900 RETURNING id;",
  },
];
const payload = { format: "pgarbor-saved-queries-v1", queries };
const secret = await generateIdentity();
const wrong = await generateIdentity();
async function encrypt(value) {
  const writer = new Encrypter();
  writer.addRecipient(await identityToRecipient(secret));
  return Buffer.from(await writer.encrypt(JSON.stringify(value)));
}
const archive = await encrypt(payload);
const invalid = await encrypt({
  ...payload,
  queries: [queries[0], queries[0]],
});
const key = Buffer.from("# Library key\n" + secret + "\n");
export async function checkOffline() {
  const dir = await mkdtemp(join(tmpdir(), "pgarbor-queries-"));
  try {
    const target = join(dir, "output");
    const run = (name, identity) =>
      spawnSync(
        process.execPath,
        [
          fileURLToPath(new URL("./recover-queries.mjs", import.meta.url)),
          join(dir, name),
          join(dir, identity),
          target,
        ],
        { encoding: "utf8" },
      );
    for (const [name, bytes] of [
      ["library.age", archive],
      ["bad.age", invalid],
      ["key", key],
      ["wrong", wrong],
    ])
      await writeFile(join(dir, name), bytes);
    expect(run("bad.age", "key").status).toBe(1);
    expect(run("library.age", "wrong").status).toBe(1);
    const result = run("library.age", "key");
    expect(result.status, result.stderr).toBe(0);
    expect(result.stdout).not.toContain("recovery_test");
    expect(run("library.age", "key").status).toBe(1);
    expect((await stat(target)).mode & 0o077).toBe(0);
    const index = JSON.parse(
      await readFile(join(target, "index.json"), "utf8"),
    );
    expect(index).toEqual(
      queries.map((q, i) => ({ file: "0" + (i + 1) + ".sql", title: q.title })),
    );
    for (const [i, entry] of index.entries()) {
      const path = join(target, entry.file);
      expect((await stat(path)).mode & 0o077).toBe(0);
      expect(await readFile(path, "utf8")).toBe(queries[i].statement);
    }
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
  console.log(
    "Offline extraction, permissions, numbered paths, wrong key and overwrite refusal passed",
  );
}
export async function checkLibrary(page, file) {
  const click = (name) =>
    page.getByRole("button", { name, exact: true }).click();
  await page.getByText("Recover saved queries", { exact: true }).click();
  const library = page.getByLabel("Encrypted query library");
  const identity = page.getByLabel("Library recovery key");
  await library.setInputFiles(file("backup.json.age", archive));
  await identity.setInputFiles(file("wrong.key", Buffer.from(wrong)));
  await click("Open library locally");
  await expect(page.getByText(/Cannot unlock backup/)).toBeVisible();
  await library.setInputFiles(file("invalid.age", invalid));
  await identity.setInputFiles(file("queries.key", key));
  await click("Open library locally");
  await expect(page.getByText(/valid PGArbor query library/)).toBeVisible();
  await library.setInputFiles(file("queries.age", archive));
  await click("Open library locally");
  await expect(page.getByText("2 of 2 saved queries")).toBeVisible();
  await page.getByLabel("Search recovered queries").fill("SHIFTED");
  await expect(page.getByText("1 of 2 saved queries")).toBeVisible();
  await click(queries[0].title);
  const save = async (label) => {
    const [dl] = await Promise.all([
      page.waitForEvent("download"),
      click(label),
    ]);
    return readFile(await dl.path(), "utf8");
  };
  expect(await save("Download selected SQL")).toBe(queries[0].statement);
  expect(JSON.parse(await save("Download all as JSON"))).toEqual(payload);
}
