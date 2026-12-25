// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { Pool } from "pg";

export async function drill({ dir, image, port, password, pool, run }) {
  const identity = join(dir, "identity");
  const destination = randomBytes(32).toString("hex");
  const command = (bin, args, env = {}) =>
    execFileSync(bin, args, {
      env: { PATH: process.env.PATH, HOME: dir, ...env },
      encoding: "utf8",
      stdio: "pipe",
      timeout: 60000,
    }).trim();
  const docker = (...args) =>
    command("docker", args, { ...process.env, POSTGRES_PASSWORD: destination });
  const common = {
    PGHOST: "127.0.0.1",
    PGUSER: "postgres",
    PGDATABASE: "postgres",
    PGARBOR_ARCHIVE: join(dir, "objects"),
  };
  command("age-keygen", ["-o", identity]);
  const backup = () =>
    command("bash", ["scripts/recovery.sh", "backup"], {
      ...common,
      PGPORT: port,
      PGPASSWORD: password,
      PGARBOR_RECIPIENT: command("age-keygen", ["-y", identity]),
    }).split(" ");
  const receipt = backup();
  const encrypted = await readFile(join(common.PGARBOR_ARCHIVE, receipt[0]));
  assert.ok(
    encrypted.toString("ascii", 0, 21).startsWith("age-encryption.org/v1"),
  );
  const container = docker(
    "run",
    "--rm",
    "-d",
    "-e",
    "POSTGRES_PASSWORD",
    "-p",
    "127.0.0.1::5432",
    image,
  );
  let recovered;
  try {
    const PGPORT = docker("port", container, "5432/tcp").split(":")[1];
    const target = {
      ...common,
      PGPORT,
      PGPASSWORD: destination,
      PGARBOR_IDENTITY: identity,
      PGARBOR_BIN: process.env.PGARBOR_BIN,
    };
    for (let i = 0; i < 60; i++) {
      try {
        command("psql", ["-Xw", "-c", "SELECT 1"], target);
        break;
      } catch {
        await delay(500);
      }
    }
    const restore = (args, env = target) =>
      command("bash", ["scripts/recovery.sh", "restore", ...args], env);
    assert.throws(
      () => restore([receipt[0], "0".repeat(64)]),
      /digest mismatch/,
    );
    command("age-keygen", ["-o", identity + "2"]);
    assert.throws(
      () => restore(receipt, { ...target, PGARBOR_IDENTITY: identity + "2" }),
      /age: error/i,
    );
    const [database, count] = restore(receipt).split(" ");
    assert.equal(count, "2");
    recovered = new Pool({
      host: common.PGHOST,
      port: Number(PGPORT),
      user: "postgres",
      password: destination,
      database,
    });
    assert.deepEqual(
      (
        await recovered.query(
          "SELECT tablename FROM pg_tables WHERE schemaname='public' ORDER BY tablename",
        )
      ).rows.map((row) => row.tablename),
      ["organization", "pga_events", "pga_projects", "team"],
    );
    assert.equal(
      (
        await recovered.query(
          "SELECT FROM pg_trigger WHERE tgrelid='public.pga_events'::regclass AND NOT tgisinternal",
        )
      ).rowCount,
      0,
    );
    for (const table of [
      "organization",
      "team",
      "pga_events",
      "pga_projects",
    ]) {
      const sql = "SELECT * FROM " + table + " t ORDER BY to_jsonb(t)::text";
      assert.deepEqual(
        (await recovered.query(sql)).rows,
        (await pool.query(sql)).rows,
      );
    }
    const path = join(dir, "restored.pga");
    for (const row of (
      await recovered.query(
        "SELECT image FROM pga_projects WHERE status='ready'",
      )
    ).rows) {
      await writeFile(path, row.image);
      assert.deepEqual(
        run("exec", path, "-c", "SELECT sum(stock) FROM varieties")
          .statements[0].rows,
        [[269]],
      );
    }
    await pool.query(
      "UPDATE pga_projects SET image=decode('ff','hex') WHERE status='ready'",
    );
    assert.throws(
      () => restore(backup()),
      /Recovered project failed verification/,
    );
    console.log(
      "Encrypted recovery into a second cluster, file checks and rejection tests passed",
    );
  } finally {
    try {
      await recovered?.end();
    } finally {
      docker("stop", container);
    }
  }
}
