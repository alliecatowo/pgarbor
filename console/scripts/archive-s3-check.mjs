// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdir, writeFile, readdir } from "node:fs/promises";
import { createInterface } from "node:readline";

// Disposable S3-compatible transport. External cloud credentials never enter this test.
export async function checkObjectStore({
  file,
  run,
  recipient,
  identity,
  env,
}) {
  const secret = randomBytes(32).toString("hex");
  const archive = "vault:pgarbor/studio";
  const remote = file("rclone.conf");
  await mkdir(file("storage/pgarbor"), { recursive: true });
  const server = spawn(
    "rclone",
    ["serve", "s3", file("storage"), "--addr", "127.0.0.1:0"],
    {
      env: {
        PATH: env.PATH,
        HOME: env.PGARBOR_STACK_HOME,
        RCLONE_AUTH_KEY: '"fixture,' + secret + '"',
      },
      stdio: ["ignore", "ignore", "pipe"],
    },
  );
  const stopped = once(server, "exit");
  const timeout = setTimeout(() => server.kill(), 10000);
  try {
    let endpoint;
    for await (const line of createInterface({ input: server.stderr })) {
      endpoint = line.match(/http:\/\/127\.0\.0\.1:\d+/)?.[0];
      if (endpoint) break;
    }
    assert.ok(endpoint, "S3 fixture did not start");
    clearTimeout(timeout);
    await writeFile(
      remote,
      `[vault]
type = s3
provider = Cloudflare
access_key_id = fixture
secret_access_key = ${secret}
endpoint = ${endpoint}
no_check_bucket = true
`,
      { mode: 0o600 },
    );
    await writeFile(
      file("archive.json"),
      JSON.stringify({ archive, recipient, maxAgeHours: 24 }),
    );
    const op = (mode) =>
      JSON.parse(
        run(process.execPath, ["scripts/stack.mjs", mode], {
          RCLONE_CONFIG: remote,
        }),
      );
    const receipt = op("backup");
    assert.deepEqual(op("backup-status"), receipt);
    assert.equal(receipt.images.count, 2);
    const receiptPath = file(receipt.object + ".json");
    const drill = (path) =>
      JSON.parse(
        run(process.execPath, ["scripts/restore-check.mjs", path], {
          RCLONE_CONFIG: remote,
          PGARBOR_ARCHIVE: archive,
          PGARBOR_IDENTITY: identity,
          PGHOST: "invalid.example",
          PGDATABASE: "never_connect",
        }),
      );
    const proof = drill(receiptPath);
    assert.equal(proof.projects, 2);
    assert.equal(proof.bytes, receipt.images.bytes);
    assert.equal(proof.digest, receipt.digest);
    assert.ok(proof.elapsedMs > 0 && proof.snapshotAgeMs >= 0);
    const altered = file("altered.json");
    await writeFile(
      altered,
      JSON.stringify({
        ...receipt,
        images: { ...receipt.images, sha256: "0".repeat(64) },
      }),
      { mode: 0o600 },
    );
    assert.throws(() => drill(altered), /compare project inventory/);
    assert.deepEqual(await readdir(file("storage/pgarbor/studio")), [
      receipt.object,
    ]);
    console.log(
      "S3 fixture restored and verified",
      proof.projects,
      "projects in",
      proof.elapsedMs,
      "ms and rejected an altered inventory",
    );
  } finally {
    clearTimeout(timeout);
    server.kill();
    await stopped;
  }
}
