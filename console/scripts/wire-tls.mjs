// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import { chmodSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import { randomBytes } from "node:crypto";
import pg from "pg";

const bin = process.env.PGARBOR_BIN;
const dir = mkdtempSync(join(tmpdir(), "pgarbor-tls-"));
const cert = join(dir, "server.crt");
const password = randomBytes(18).toString("hex");
const opts = {
  cwd: dir,
  encoding: "utf8",
  timeout: 15000,
  env: {
    PATH: process.env.PATH,
    HOME: dir,
    PGCONNECT_TIMEOUT: "4",
    PGGSSENCMODE: "disable",
    PGSSLROOTCERT: cert,
    PGPASSWORD: password,
  },
  stdio: "pipe",
};
const cli = (...args) => execFileSync(bin, args, opts);
const db = "fixture.pga";
const base = ["--json", "serve", db, "--port", "0", "--auth", "scram-sha-256"];
const tls = ["-c", "ssl=on"];
function rejected(args, pattern) {
  const run = spawnSync(bin, [...base, ...args], opts);
  assert.ok(run.status > 0);
  assert.match(run.stderr + run.stdout, pattern);
}
async function exercise(minimum) {
  const child = spawn(
    bin,
    [...base, ...tls, "-c", "ssl_min_protocol_version=" + minimum],
    {
      ...opts,
      timeout: 45000,
    },
  );
  const exit = once(child, "exit");
  try {
    const lines = createInterface({ input: child.stdout });
    const [line] = await Promise.race([
      once(lines, "line"),
      exit.then(() => {
        throw Error("TLS server did not start");
      }),
    ]);
    const { url, port } = JSON.parse(line);
    assert.equal(
      url,
      "postgres://postgres@127.0.0.1:" + port + "/postgres?sslmode=verify-full",
    );
    const sql = (dsn, statement = "SELECT 42") =>
      execFileSync(
        "psql",
        ["-XAtw", "-v", "ON_ERROR_STOP=1", dsn, "-c", statement],
        opts,
      ).trim();
    assert.equal(
      sql(url, "SHOW ssl; SHOW ssl_library; SHOW ssl_min_protocol_version"),
      "on\nrustls\n" + minimum,
    );
    assert.equal(sql(url + "&sslnegotiation=direct"), "42");
    assert.equal(sql(url.replace("verify-full", "require")), "42");
    assert.throws(() => sql(url.replace("verify-full", "disable")));
    assert.throws(() => sql(url + "&sslrootcert=" + join(dir, "other.crt")));
    assert.throws(() =>
      sql(url.replace("127.0.0.1", "wrong.example") + "&hostaddr=127.0.0.1"),
    );
    if (minimum === "TLSv1.3")
      assert.throws(() => sql(url + "&ssl_max_protocol_version=TLSv1.2"));
    else assert.equal(sql(url + "&ssl_max_protocol_version=TLSv1.2"), "42");
    for (const branch of ["main", "preview"]) {
      const out = cli(
        "branch",
        "exec",
        branch,
        "--db",
        db,
        "--",
        "sh",
        "-ec",
        'case "$DATABASE_URL" in *sslmode=verify-full) ;; *) exit 9 ;; esac; psql -XAtw "$DATABASE_URL" -c "SELECT 42"',
      );
      assert.equal(out.trim(), "42");
    }
    const client = new pg.Client({
      host: "127.0.0.1",
      port,
      database: "postgres",
      user: "postgres",
      password,
      ssl: { ca: readFileSync(cert) },
      connectionTimeoutMillis: 5000,
      query_timeout: 8000,
    });
    try {
      await client.connect();
      assert.equal(client.connection.stream.authorized, true);
      await delay(250);
      const value = "x".repeat(180000);
      const { rows } = await client.query("SELECT $1::text AS payload", [
        value,
      ]);
      assert.equal(rows[0].payload === value, true);
    } finally {
      await client.end();
    }
    console.log(
      minimum,
      "verified psql upgrade and direct, SCRAM, branch leases, idle and large pg frames passed",
    );
  } finally {
    child.kill("SIGTERM");
    const [status] = await exit;
    assert.equal(status, 0);
  }
}
try {
  for (const name of ["server", "other"]) {
    execFileSync(
      "openssl",
      [
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-days",
        "1",
        "-subj",
        "/CN=localhost",
        "-addext",
        "subjectAltName=IP:127.0.0.1",
        "-out",
        name + ".crt",
        "-keyout",
        name + ".key",
      ],
      opts,
    );
    chmodSync(join(dir, name + ".key"), 0o600);
  }
  cli("init", db);
  execFileSync(bin, ["exec", db], {
    ...opts,
    input: "ALTER ROLE postgres PASSWORD '" + password + "';\n",
  });
  cli("branch", "create", "preview", "--from", "main", "--db", db);
  rejected(["-c", "ssl_key_file=server.key"], /require -c ssl=on/);
  rejected([...tls, "-c", "ssl_key_file=other.key"], /mismatched/);
  rejected([...tls, "-c", "ssl_cert_file=missing.crt"], /ssl_cert_file/);
  rejected([...tls, "--socket-dir", dir], /TCP only/);
  rejected([...tls, "--transcript", "wire.jsonl"], /transcript/);
  chmodSync(join(dir, "server.key"), 0o644);
  rejected(tls, /must be private/);
  chmodSync(join(dir, "server.key"), 0o600);
  await exercise("TLSv1.2");
  await exercise("TLSv1.3");
} finally {
  rmSync(dir, { recursive: true, force: true });
}
