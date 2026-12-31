// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { observe, controlResult } from "./stack-output.mjs";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import {
  existsSync,
  unlinkSync,
  lstatSync,
  readFileSync,
  writeFileSync,
} from "node:fs";
import { homedir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { archiveStack } from "./stack-backup.mjs";
import { Client } from "pg";
import { directoryForHosts } from "../lib/tenants.ts";

process.umask(0o077);
const dir = resolve(
  process.env.PGARBOR_STACK_HOME || join(homedir(), ".pgarbor-private"),
);
const file = (name) => join(dir, name);
const data = file("postgres");
const base = {
  PATH: process.env.PATH,
  LANG: "C",
  NEXT_TELEMETRY_DISABLED: "1",
};
const dbPort = process.env.PGARBOR_STACK_DB_PORT ?? "55439";
const port = process.env.PGARBOR_STACK_PORT ?? "3019";
const roles = [
  "postgres",
  "pgarbor_owner",
  "pgarbor_web",
  "pgarbor_worker",
  "session",
];
const children = [];
let stopping = false;
let ready = false;
let stage = "check private directory and identity.json";
const stop = () => {
  stopping = true;
};
for (const signal of ["SIGINT", "SIGTERM"]) process.on(signal, stop);

function privatePath(path, directory = false) {
  const info = lstatSync(path);
  if (
    info.uid !== process.getuid() ||
    info.mode & 0o077 ||
    !(directory ? info.isDirectory() : info.isFile())
  )
    throw Error();
}
function launch(component, bin, args, env, cwd) {
  const child = spawn(bin, args, {
    env,
    cwd,
    stdio: ["ignore", "ignore", "pipe"],
    detached: true,
  });
  observe(
    component,
    child,
    () => stopping,
    () => ready,
  );
  const done = new Promise((resolve) => {
    child.once("error", resolve);
    child.once("exit", resolve);
  });
  const entry = { child, done, exited: false };
  done.then(() => {
    entry.exited = true;
  });
  children.push(entry);
  return child;
}
function running() {
  if (stopping || children.some((c) => c.exited)) throw Error();
}
async function waitUntil(fn, attempts = 300) {
  for (let i = 0; i < attempts; i++) {
    running();
    if (await fn()) return;
    await delay(100);
  }
  throw Error();
}

async function main() {
  privatePath(dir, true);
  for (const p of [port, dbPort])
    if (
      !/^[1-9]\d{3,4}$/.test(p) ||
      Number(p) > 65535 ||
      Number(p) < 1024 ||
      port === dbPort
    )
      throw Error();
  const mode = process.argv[2];
  if (
    ![
      "export-only",
      "resume",
      "organization",
      "capacity",
      "start",
      "backup",
      "backup-status",
      "record-restore",
      "reconcile-sandbox",
      "reconcile-invoices",
      "reconcile-cycles",
      "reconcile-payments",
    ].includes(mode)
  )
    throw Error();
  privatePath(file("identity.json"));
  const {
    BETTER_AUTH_URL,
    PGARBOR_OIDC_CLIENT_ID,
    PGARBOR_OIDC_CLIENT_SECRET,
    PGARBOR_OIDC_ISSUER,
    PGARBOR_ORGANIZATION_CREATORS,
  } = JSON.parse(readFileSync(file("identity.json"), "utf8"));
  const keys = file("keys.json");
  const first = !existsSync(keys);
  if (first && (mode !== "start" || existsSync(data))) throw Error();
  if (!first) privatePath(keys);
  const values = first
    ? Object.fromEntries(
        roles.map((role) => [role, randomBytes(32).toString("hex")]),
      )
    : JSON.parse(readFileSync(keys, "utf8"));
  for (const name of roles)
    if (!/^[a-f0-9]{64}$/.test(values[name])) throw Error();
  const db = (role) =>
    "postgres://" +
    role +
    ":" +
    values[role] +
    "@127.0.0.1:" +
    dbPort +
    "/postgres";
  const sandboxPath = file("stripe-sandbox.json");
  let sandbox;
  if (
    [
      "start",
      "resume",
      "export-only",
      "reconcile-sandbox",
      "reconcile-invoices",
      "reconcile-cycles",
      "reconcile-payments",
    ].includes(mode) &&
    existsSync(sandboxPath)
  ) {
    privatePath(sandboxPath);
    sandbox = readFileSync(sandboxPath, "utf8");
  }
  const tenants = (exportOnly = false) =>
    JSON.stringify([
      {
        BETTER_AUTH_URL,
        BETTER_AUTH_SECRET: values.session,
        PGARBOR_STRIPE_SANDBOX: sandbox,
        PGARBOR_OIDC_CLIENT_ID,
        PGARBOR_OIDC_CLIENT_SECRET,
        PGARBOR_OIDC_ISSUER,
        PGARBOR_ORGANIZATION_CREATORS,
        DATABASE_URL: db("pgarbor_web"),
        PGARBOR_EXPORT_ONLY: exportOnly ? "1" : undefined,
      },
    ]);
  const hosts = directoryForHosts(tenants());
  if (
    [
      "capacity",
      "organization",
      "backup",
      "reconcile-sandbox",
      "reconcile-invoices",
      "reconcile-cycles",
      "reconcile-payments",
    ].includes(mode)
  ) {
    stage = "locate running stack on configured database port";
    privatePath(data, true);
    const pid = readFileSync(join(data, "postmaster.pid"), "utf8").split("\n");
    if (pid[3] !== dbPort || pid[7]?.trim() !== "ready") throw Error();
    process.kill(Number(pid[0]), 0);
  }
  if (
    mode === "reconcile-sandbox" ||
    mode === "reconcile-invoices" ||
    mode === "reconcile-cycles" ||
    mode === "reconcile-payments"
  ) {
    stage =
      "reconcile test subscriptions (check stripe-sandbox.json and migration 018)";
    if (process.argv.length !== 3) throw Error();
    const { report } = await import("./sandbox-reconcile.mjs");
    await report(
      hosts,
      mode === "reconcile-payments"
        ? "payments"
        : mode === "reconcile-cycles"
          ? "cycles"
          : mode === "reconcile-invoices",
    );
    return;
  }
  if (
    mode === "backup" ||
    mode === "backup-status" ||
    mode === "record-restore"
  ) {
    stage =
      mode === "record-restore"
        ? "record a private restore report (check receipt history, timing and record-restore.lock)"
        : mode === "backup"
          ? "archive projects (check archive.json, running stack and storage access)"
          : "verify the latest backup (check freshness, binding and remote digest)";
    await archiveStack({
      mode,
      file,
      privatePath,
      origin: BETTER_AUTH_URL,
      issuer: PGARBOR_OIDC_ISSUER,
      dbPort,
      connectionString: db("postgres"),
    });
    return;
  }
  const control = (...args) =>
    controlResult(
      spawnSync(process.execPath, ["scripts/control.mjs", ...args], {
        env: { ...base, PGARBOR_MIGRATION_URL: db("pgarbor_owner") },
        encoding: "utf8",
        stdio: ["ignore", "pipe", "pipe"],
        timeout: 90000,
      }),
    );
  const marker = file("export-only");
  if (mode === "capacity" || mode === "organization") {
    stage = "change organization settings while projects are paused";
    if (lstatSync(marker, { throwIfNoEntry: false })) throw Error();
    stage = "configure organization on running stack";
    control("bind", BETTER_AUTH_URL, PGARBOR_OIDC_ISSUER);
    control(mode, ...process.argv.slice(3));
    return;
  }
  if (!process.env.PGARBOR_STACK_BUILD || !process.env.PGARBOR_BIN)
    throw Error();
  stage = "initialize PostgreSQL";
  if (first) {
    writeFileSync(keys, JSON.stringify(values), { flag: "wx", mode: 0o600 });
    const pw = file("init.password");
    writeFileSync(pw, values.postgres + "\n", { flag: "wx", mode: 0o600 });
    try {
      execFileSync(
        "initdb",
        [
          "-D",
          data,
          "-U",
          "postgres",
          "-A",
          "scram-sha-256",
          "--pwfile=" + pw,
          "--encoding=UTF8",
          "--locale=C",
        ],
        {
          env: base,
          stdio: "ignore",
        },
      );
    } finally {
      unlinkSync(pw);
    }
  }
  privatePath(data, true);
  stage = "start PostgreSQL";
  const postgres = launch(
    "database",
    "postgres",
    [
      "-D",
      data,
      "-h",
      "127.0.0.1",
      "-k",
      "",
      "-p",
      dbPort,
      "-c",
      "log_min_error_statement=panic",
      "-c",
      "log_parameter_max_length_on_error=0",
    ],
    base,
  );
  const pid = join(data, "postmaster.pid");
  await waitUntil(() => {
    if (!existsSync(pid)) return false;
    const lines = readFileSync(pid, "utf8").split("\n");
    return lines[0] === String(postgres.pid) && lines[7]?.trim() === "ready";
  });
  if (first) {
    stage = "create application roles";
    const admin = new Client({
      connectionString: db("postgres"),
      connectionTimeoutMillis: 5000,
    });
    await admin.connect();
    try {
      await admin.query("BEGIN");
      for (const role of roles.slice(1, 4))
        await admin.query(
          "CREATE ROLE " + role + " LOGIN PASSWORD '" + values[role] + "'",
        );
      await admin.query("ALTER DATABASE postgres OWNER TO pgarbor_owner");
      await admin.query("COMMIT");
    } finally {
      await admin.end();
    }
  }
  stage = "apply migrations and verify tenant";
  control("apply");
  control("bind", BETTER_AUTH_URL, PGARBOR_OIDC_ISSUER);
  running();
  // Change the persisted mode only after this process owns the database
  // and the database has been matched to the configured origin and issuer.
  stage = "check export-only mode";
  const paused = lstatSync(marker, { throwIfNoEntry: false });
  if (paused) privatePath(marker);
  if (mode === "export-only" && !paused)
    writeFileSync(marker, "Paused project operations\n", {
      flag: "wx",
      mode: 0o600,
    });
  if (mode === "resume") {
    stage = "resume a paused stack";
    if (!paused) throw Error();
    unlinkSync(marker);
  }
  const exportOnly = mode === "export-only" || (mode !== "resume" && !!paused);
  if (exportOnly)
    console.log("Export-only mode. Project worker and server SQL paused.");
  let socket;
  if (!exportOnly && process.env.PGARBOR_STACK_COMPUTE === "docker") {
    stage = "start isolated SQL runner";
    socket = file("sql-" + randomBytes(5).toString("hex") + ".sock");
    launch("runner", process.execPath, ["scripts/compute.mjs"], {
      ...base,
      HOME: process.env.HOME,
      PGARBOR_COMPUTE_SOCKET: socket,
    });
    await waitUntil(() => existsSync(socket), 1350);
  }
  stage = "start worker and console";
  if (!exportOnly)
    launch("worker", process.execPath, ["worker/start.mjs", "start"], {
      ...base,
      DATABASE_URL: db("pgarbor_worker"),
      PGARBOR_BIN: process.env.PGARBOR_BIN,
    });
  launch(
    "web",
    process.execPath,
    ["node_modules/next/dist/bin/next", "start", "-H", "127.0.0.1", "-p", port],
    {
      ...base,
      PGARBOR_TENANTS: tenants(exportOnly),
      PGARBOR_SENTRY_DSN: process.env.PGARBOR_SENTRY_DSN,
      PGARBOR_COMPUTE_SOCKET: socket,
      PGARBOR_COVERAGE: file("coverage.json"),
      NODE_EXTRA_CA_CERTS: process.env.NODE_EXTRA_CA_CERTS,
    },
    process.env.PGARBOR_STACK_BUILD,
  );
  await waitUntil(async () => {
    const res = await fetch("http://127.0.0.1:" + port + "/", {
      signal: AbortSignal.timeout(2000),
    }).catch(() => null);
    await res?.body?.cancel();
    return res?.ok;
  });
  ready = true;
  console.log("Private stack listening on 127.0.0.1:" + port);
  stage = "supervise private stack";
  while (!stopping) {
    running();
    await delay(300);
  }
}
try {
  await main();
} catch {
  if (!stopping) {
    console.error("Private stack failed to " + stage);
    process.exitCode = 1;
  }
} finally {
  stopping = true;
  for (const { child, done, exited } of children.reverse()) {
    if (exited) continue;
    const database = child.spawnfile === "postgres";
    child.kill(database ? "SIGINT" : "SIGTERM");
    const timeout = database
      ? null
      : setTimeout(() => child.kill("SIGKILL"), 15000);
    await done;
    clearTimeout(timeout);
  }
}
