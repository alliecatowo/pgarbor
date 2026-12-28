// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createHash } from "node:crypto";
import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { mkdtemp, readFile, rm, writeFile, lstat } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { closedUsage } from "./hosted-shadow.mjs";

const hash = (text) => createHash("sha256").update(text).digest("hex");
export function batch(exports, now = Date.now()) {
  const { reportId, rows } = closedUsage(exports, now);
  const account = hash("pgarbor-warehouse-v1/" + reportId);
  const body =
    rows
      .map((row) => JSON.stringify({ version: 1, account, ...row }))
      .join("\n") + "\n";
  const digest = hash(body);
  return {
    body,
    digest,
    name: "pgarbor-usage-" + digest + ".json",
    days: rows.length,
  };
}

export async function upload(profile, volume, data) {
  if (
    !/^[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}$/.test(profile) ||
    !/^dbfs:\/Volumes(?:\/[a-zA-Z0-9_-]{1,127}){3,8}$/.test(volume)
  )
    throw Error(
      "Choose a named CLI profile and dbfs:/Volumes/catalog/schema/volume path using letters, digits, underscores or hyphens.",
    );
  // A named profile must select the workspace even in an unrelated CI shell.
  const env = Object.fromEntries(
    Object.entries(process.env).filter(
      ([key]) =>
        !key.startsWith("DATABRICKS_") || key === "DATABRICKS_CONFIG_FILE",
    ),
  );
  const dir = await mkdtemp(join(tmpdir(), "pgarbor-usage-"));
  const destination = volume + "/" + data.name;
  const cli = (...args) =>
    promisify(execFile)("databricks", ["fs", ...args, "--profile", profile], {
      cwd: dir,
      env,
      timeout: 90000,
      maxBuffer: 1048576,
      encoding: "buffer",
    });
  try {
    const path = join(dir, data.name);
    await writeFile(path, data.body, { flag: "wx", mode: 0o600 });
    // An interrupted request or repeat may already have created the object.
    // Only read-back of the exact intended bytes counts as success.
    await cli("cp", path, destination, "--overwrite=false").catch(() => {});
    const remote = await cli("cat", destination).catch(() => null);
    if (!remote || !remote.stdout.equals(Buffer.from(data.body)))
      throw Error(
        "Could not verify the destination. Check the profile, volume permissions and existing object before retrying.",
      );
    return destination;
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

async function main([action, ...args]) {
  const profile = action === "upload" ? args.shift() : null;
  const target = args.shift();
  if (
    !["prepare", "upload"].includes(action) ||
    !target ||
    args.length < 1 ||
    args.length > 31
  )
    throw Error(
      "Use prepare DIRECTORY CSV... or upload PROFILE dbfs:/Volumes/CATALOG/SCHEMA/VOLUME CSV...",
    );
  const files = await Promise.all(
    args.map(async (path) => {
      const info = await lstat(path);
      if (!info.isFile() || info.size > 65536)
        throw Error("Use regular Usage CSV files up to 64 KiB.");
      return readFile(path, "utf8");
    }),
  );
  const data = batch(files);
  if (action === "prepare") {
    const path = join(target, data.name);
    await writeFile(path, data.body, { flag: "wx", mode: 0o600 });
    console.log("Prepared", data.days, "closed UTC days in", path);
  } else {
    console.log(
      "Verified",
      data.days,
      "closed UTC days at",
      await upload(profile, target, data),
    );
  }
}
if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(process.argv[1]).href
) {
  try {
    await main(process.argv.slice(2));
  } catch (error) {
    console.error(
      error.code
        ? "Could not read inputs or create a new local file. Check permissions and existing files."
        : error.message,
    );
    process.exitCode = 2;
  }
}
