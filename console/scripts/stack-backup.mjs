// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { execFileSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { readFileSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import { isAbsolute } from "node:path";
import { inventory, inventoryQuery } from "./image-inventory.mjs";
import { Client } from "pg";

function publish(path, data) {
  const temp = path + "." + randomBytes(12).toString("hex") + ".tmp";
  writeFileSync(temp, JSON.stringify(data) + "\n", { flag: "wx", mode: 0o600 });
  renameSync(temp, path);
}

export async function archiveStack({
  mode,
  file,
  privatePath,
  origin,
  issuer,
  dbPort,
  connectionString,
}) {
  if (process.argv.length !== (mode === "record-restore" ? 4 : 3))
    throw Error();
  const config = file("archive.json");
  privatePath(config);
  const { archive, recipient, maxAgeHours } = JSON.parse(
    readFileSync(config, "utf8"),
  );
  if (
    typeof archive !== "string" ||
    (!isAbsolute(archive) && !/^[a-zA-Z0-9_-]+:[^/]/.test(archive)) ||
    typeof recipient !== "string" ||
    !/^age1[a-z0-9]+$/.test(recipient) ||
    !Number.isInteger(maxAgeHours) ||
    maxAgeHours < 1 ||
    maxAgeHours > 168
  )
    throw Error();
  const env = {
    PATH: process.env.PATH,
    HOME: process.env.HOME,
    PGARBOR_ARCHIVE: archive,
    PGARBOR_RECIPIENT: recipient,
    RCLONE_CONFIG: process.env.RCLONE_CONFIG,
  };
  const latest = file("latest-backup.json");
  // Accept evidence only through the private operator account. No browser writes.
  if (mode === "record-restore") {
    const report = process.argv[3];
    if (!isAbsolute(report)) throw Error();
    privatePath(report);
    privatePath(latest);
    const receipt = JSON.parse(readFileSync(latest, "utf8"));
    const evidence = JSON.parse(readFileSync(report, "utf8"));
    const { object, elapsedMs, snapshotAgeMs, projects, bytes, digest } =
      evidence;
    const started = Date.parse(evidence.started);
    if (
      typeof object !== "string" ||
      !/^pgarbor-[0-9a-f-]{36}\.dump\.age$/.test(object) ||
      receipt.origin !== origin ||
      receipt.issuer !== issuer ||
      receipt.archive !== archive ||
      receipt.recipient !== recipient ||
      receipt.object !== object ||
      typeof digest !== "string" ||
      !/^[0-9a-f]{64}$/.test(digest) ||
      receipt.digest !== digest ||
      !Number.isSafeInteger(projects) ||
      projects < 1 ||
      projects !== receipt.images?.count ||
      !Number.isSafeInteger(bytes) ||
      bytes < 1 ||
      bytes !== receipt.images.bytes ||
      !Number.isSafeInteger(elapsedMs) ||
      elapsedMs < 1 ||
      !Number.isSafeInteger(snapshotAgeMs) ||
      snapshotAgeMs < 0 ||
      !(
        started >= Date.parse(receipt.verified) &&
        started + elapsedMs <= Date.now() &&
        started - Date.parse(receipt.started) === snapshotAgeMs
      )
    )
      throw Error();
    publish(file("coverage.json." + object + ".restore"), {
      object,
      started,
      elapsedMs,
    });
    publish(file("last-tested-backup.json"), receipt);
    console.log("Recorded operator restore check");
    return;
  }

  if (mode === "backup-status") {
    privatePath(latest);
    const receipt = JSON.parse(readFileSync(latest, "utf8"));
    if (!/^pgarbor-[0-9a-f-]{36}\.dump\.age$/.test(receipt.object))
      throw Error();
    let ok = false;
    try {
      const now = Date.now();
      const started = Date.parse(receipt.started);
      const verified = Date.parse(receipt.verified);
      const age = now - started;
      if (
        receipt.origin !== origin ||
        receipt.issuer !== issuer ||
        receipt.archive !== archive ||
        receipt.recipient !== recipient ||
        !Number.isFinite(age) ||
        !Number.isFinite(verified) ||
        verified < started ||
        verified > now ||
        age < 0 ||
        age > maxAgeHours * 3600000
      )
        throw Error();
      execFileSync(
        "bash",
        ["scripts/recovery.sh", "verify", receipt.object, receipt.digest],
        { env, stdio: "pipe" },
      );
      ok = true;
    } finally {
      // Each archive has its own result. A slow check cannot overwrite a newer backup.
      publish(file("coverage.json." + receipt.object), {
        checked: Date.now(),
        ok,
      });
    }
    console.log(JSON.stringify(receipt));
    return;
  }

  // Serialize writers across schedulers. No owner or bootstrap password enters the dump pipeline.
  const db = new Client({ connectionString, connectionTimeoutMillis: 5000 });
  await db.connect();
  try {
    const binding = await db.query(
      "SELECT pg_try_advisory_lock(51219489) AS locked FROM public.pga_tenant WHERE origin=$1 AND issuer=$2",
      [origin, issuer],
    );
    if (!binding.rows[0]?.locked) throw Error();
    const role = "pga_backup_" + randomBytes(12).toString("hex");
    const pass = randomBytes(32).toString("hex");
    const path = file(role + ".pgpass");
    const expires = new Date(Date.now() + 5 * 60000).toISOString();
    const started = new Date().toISOString();
    let result, included, images;
    await db.query(`BEGIN;
      CREATE ROLE ${role} LOGIN PASSWORD '${pass}' VALID UNTIL '${expires}';
      GRANT USAGE ON SCHEMA public TO ${role};
      GRANT SELECT ON public.organization,public.team,public.pga_projects,public.pga_events TO ${role};
      COMMIT`);
    try {
      writeFileSync(path, `127.0.0.1:${dbPort}:postgres:${role}:${pass}\n`, {
        flag: "wx",
        mode: 0o600,
      });
      try {
        // The inventory and pg_dump must see the same commits, including concurrent builds.
        await db.query("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY");
        const {
          rows: [{ snapshot }],
        } = await db.query("SELECT pg_export_snapshot() AS snapshot");
        const { rows } = await db.query(inventoryQuery);
        included = rows.map(({ id, team, generation }) => ({
          id,
          team,
          generation,
        }));
        images = inventory(rows);
        result = execFileSync("bash", ["scripts/recovery.sh", "backup"], {
          env: {
            ...env,
            PGARBOR_DUMP_SNAPSHOT: snapshot,
            PGHOST: "127.0.0.1",
            PGUSER: role,
            PGPORT: dbPort,
            PGDATABASE: "postgres",
            PGPASSFILE: path,
          },
          stdio: "pipe",
          encoding: "utf8",
        }).trim();
      } finally {
        try {
          await db.query("ROLLBACK");
        } finally {
          unlinkSync(path);
        }
      }
    } finally {
      await db.query(`REVOKE SELECT ON public.organization,public.team,public.pga_projects,public.pga_events FROM ${role};
        REVOKE USAGE ON SCHEMA public FROM ${role};
        DROP ROLE ${role}`);
    }
    const [object, digest] = result.split(" ");
    if (
      !/^pgarbor-[0-9a-f-]{36}\.dump\.age$/.test(object) ||
      !/^[0-9a-f]{64}$/.test(digest)
    )
      throw Error();
    const receipt = {
      started,
      verified: new Date().toISOString(),
      origin,
      issuer,
      archive,
      recipient,
      object,
      digest,
      images,
    };
    const record = file(object + ".json");
    writeFileSync(record, JSON.stringify(receipt) + "\n", {
      flag: "wx",
      mode: 0o600,
    });
    publish(file("coverage.json." + object), {
      checked: Date.parse(receipt.verified),
      ok: true,
    });
    publish(latest, receipt);
    publish(file("coverage.json"), {
      origin,
      issuer,
      object,
      started: Date.parse(started),
      verified: Date.parse(receipt.verified),
      maxAgeHours,
      included,
    });
    console.log(JSON.stringify(receipt));
  } finally {
    await db.end();
  }
}
