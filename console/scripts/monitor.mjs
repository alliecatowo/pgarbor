// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { randomBytes } from "node:crypto";
import { execFileSync } from "node:child_process";
import { setTimeout as delay } from "node:timers/promises";
import assert from "node:assert/strict";
import { Pool } from "pg";

async function checkDatadogFile() {
  const dir = await mkdtemp(join(tmpdir(), "pga-metrics-"));
  const file = join(dir, "key");
  const check = (change = {}) =>
    execFileSync(process.execPath, ["ops/check-datadog.mjs"], {
      env: {
        PGARBOR_DD_SITE: "datadoghq.com",
        PGARBOR_FLEET: "pilot-test",
        PGARBOR_DD_API_KEY_FILE: file,
        ...change,
      },
      stdio: "pipe",
    });
  try {
    const key = randomBytes(16).toString("hex");
    const denied = (e) => e.status === 2 && !e.stderr.toString().includes(key);
    for (const text of [
      "",
      key + "\n",
      key + "\nother",
      "key: " + key,
      key + " ",
    ]) {
      await writeFile(file, text);
      assert.throws(() => check(), denied);
    }
    await writeFile(file, key);
    check();
    for (const settings of [
      { PGARBOR_DD_SITE: "another.example.org" },
      { PGARBOR_DD_API_KEY_FILE: "relative" },
      { PGARBOR_FLEET: "" },
      { PGARBOR_FLEET: "team@example.org" },
    ])
      assert.throws(() => check(settings), denied);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

async function checkWebhookFile() {
  const dir = await mkdtemp(join(tmpdir(), "pga-notify-"));
  const file = join(dir, "endpoint");
  const check = () =>
    execFileSync(process.execPath, ["ops/check-webhook.mjs"], {
      env: { PGARBOR_ALERT_WEBHOOK_FILE: file },
      stdio: "pipe",
    });
  try {
    for (const url of [
      "",
      "http://example.invalid/private",
      "https://private@example.invalid/",
      "https://example.invalid/#private",
      "https://example.invalid/\nhttps://example.invalid/private",
    ]) {
      await writeFile(file, url);
      assert.throws(
        check,
        (e) => e.status === 2 && !e.stderr.toString().includes("private"),
      );
    }
    await writeFile(file, "https://example.invalid/alerts?key=private\n");
    check();
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}
export async function checkMonitoring({
  pool,
  container,
  port,
  docker,
  call,
  other,
  worker,
}) {
  await checkWebhookFile();
  await checkDatadogFile();
  const name = "pilot" + randomBytes(8).toString("hex");
  const password = randomBytes(24).toString("hex");
  const admin = randomBytes(24).toString("hex");
  const view = await readFile("migrations/002-monitoring.sql", "utf8");
  await pool.query(view);
  await pool.query(view);
  const actor = "private-" + randomBytes(16).toString("hex");
  const {
    rows: [project],
  } = await pool.query(
    "SELECT id,team FROM pga_projects WHERE status='ready' LIMIT 1",
  );
  const { rows: starts } = await pool.query(
    `INSERT INTO pga_events(team,project,actor,action,at)
     SELECT $1,$2,$3,'query-started',now()-age FROM
     unnest(ARRAY[interval '5 min',interval '4 min',interval '3 min',interval '16 min',interval '90 sec']) age
     RETURNING event_id`,
    [project.team, project.id, actor],
  );
  const finish = (index, action, ms, failure = null) =>
    pool.query(
      `INSERT INTO pga_events(team,project,actor,action,query_start,query_ms,query_failure)
     VALUES($1,$2,$3,$4,$5,$6,$7)`,
      [
        project.team,
        project.id,
        actor,
        action,
        starts[index].event_id,
        ms,
        failure,
      ],
    );
  await finish(0, "query-finished", 75);
  await finish(1, "query-failed", 320, "statement");
  // Keep one legacy failure unclassified and age out only runner failures.
  const reasons = [
    null,
    ...Array(5).fill("busy"),
    ...Array(3).fill("stopped"),
    ...Array(2).fill("unavailable"),
  ];
  const runnerIds = [];
  for (const reason of reasons) {
    const {
      rows: [entry],
    } = await pool.query(
      "INSERT INTO pga_events(team,project,actor,action) VALUES($1,$2,$3,'query-started') RETURNING event_id",
      [project.team, project.id, actor],
    );
    starts.push(entry);
    if (reason) runnerIds.push(entry.event_id);
    await finish(starts.length - 1, "query-failed", 40, reason);
  }
  await finish(4, "query-disconnected", 135);
  await pool.query(`CREATE ROLE observer LOGIN PASSWORD '${password}';
    GRANT SELECT ON public.pga_health TO observer`);
  const observer = new Pool({
    host: "127.0.0.1",
    port: Number(port),
    user: "observer",
    database: "postgres",
    password,
  });
  try {
    await assert.rejects(observer.query("SELECT actor FROM pga_owner_pauses"), {
      code: "42501",
    });
    await assert.rejects(
      observer.query("SELECT organization FROM pga_export_windows"),
      { code: "42501" },
    );
    await assert.rejects(observer.query("SELECT image FROM pga_projects"), {
      code: "42501",
    });
    await assert.rejects(observer.query("SELECT actor FROM pga_events"), {
      code: "42501",
    });
    assert.equal(
      (await observer.query("SELECT ready FROM pga_health")).rows[0].ready,
      "2",
    );
  } finally {
    await observer.end();
  }
  const queued = await call(
    { name: "Delayed", template: "blank" },
    null,
    other.id,
  );
  assert.equal(queued.status, 202);
  await pool.query(
    "UPDATE pga_projects SET created_at=now()-interval '5 minutes' WHERE status='queued'",
  );
  const {
    rows: [{ org }],
  } = await pool.query(
    'SELECT "organizationId" AS org FROM public.team WHERE id=$1',
    [other.id],
  );
  const decision = (organization, paused, age) =>
    pool.query(
      `INSERT INTO public.pga_owner_pauses (organization,revision,actor,paused,at)
     SELECT $1,coalesce(max(revision),0)+1,$2,$3,now()-$4::interval
     FROM public.pga_owner_pauses WHERE organization=$1`,
      [organization, actor, paused, age],
    );
  const totals = async () =>
    (
      await pool.query({
        text: "SELECT paused_orgs,owner_pauses,operator_pauses,owner_pauses_over_day FROM public.pga_health",
        rowMode: "array",
      })
    ).rows[0].map(Number);
  await decision("deleted-" + org, true, "30 hours");
  await decision(org, true, "23 hours");
  assert.deepEqual(await totals(), [1, 1, 0, 0]);
  // Latest revision wins even when the database clock moves backwards.
  await decision(org, true, "25 hours");
  await pool.query(
    "INSERT INTO public.pga_export_windows(organization) VALUES ($1)",
    [org],
  );
  assert.deepEqual(await totals(), [1, 1, 1, 1]);
  const compose = (...args) =>
    execFileSync(
      "docker",
      [
        "compose",
        "-p",
        name,
        "-f",
        "ops/compose.yml",
        "-f",
        "ops/notify.yml",
        "-f",
        "ops/datadog.yml",
        "-f",
        "ops/monitor-test.yml",
        ...args,
      ],
      {
        encoding: "utf8",
        timeout: 180000,
        env: {
          ...process.env,
          PGARBOR_METRICS_DSN: `postgres://observer:${password}@control:5432/postgres?sslmode=disable`,
          PGARBOR_CONTROL_NETWORK: name,
          PGARBOR_ALERT_WEBHOOK_FILE: process.cwd() + "/ops/test-url.txt",
          PGARBOR_DD_API_KEY_FILE: process.cwd() + "/ops/test-datadog-key.txt",
          PGARBOR_FLEET: "pilot-test",
          PGARBOR_GRAFANA_PORT: "0",
          GF_SECURITY_ADMIN_PASSWORD: admin,
        },
      },
    ).trim();
  docker("network", "create", "--internal", name);
  try {
    docker("network", "connect", "--alias", "control", name, container);
    compose("up", "-d", "--wait");
    const [relay] = JSON.parse(
      docker("inspect", compose("ps", "-q", "datadog")),
    );
    assert.ok(!JSON.stringify(relay.Config.Env).includes(password));
    assert.ok(!JSON.stringify(relay.Config.Env).includes(admin));
    assert.ok(
      !JSON.stringify(relay.Config.Env).includes(
        "0123456789abcdef0123456789abcdef",
      ),
    );
    assert.ok(!Object.hasOwn(relay.NetworkSettings.Networks, name));
    const address = compose("port", "grafana", "3000");
    assert.match(address, /^127\.0\.0\.1:\d+$/);
    const get = async (path) => {
      const response = await fetch("http://" + address + "/api/" + path, {
        headers: {
          Authorization:
            "Basic " + Buffer.from("admin:" + admin).toString("base64"),
        },
        signal: AbortSignal.timeout(4000),
        redirect: "error",
      });
      if (!response.ok) throw Error("Grafana response " + response.status);
      return response.json();
    };
    const query = (path) =>
      get("datasources/proxy/uid/pgarbor/api/v1/" + path).then((r) => r.data);
    async function poll(test) {
      for (let retry = 0; ; retry++) {
        try {
          await test();
          return;
        } catch (e) {
          if (retry >= 50) throw e;
          await delay(1000);
        }
      }
    }
    const delivered = async (alert, status) =>
      poll(async () => {
        const messages = compose(
          "logs",
          "--no-log-prefix",
          "--no-color",
          "receiver",
        )
          .split("\n")
          .filter(Boolean)
          .map((line) => JSON.parse(line));
        for (const { body } of messages) {
          for (const privateValue of [
            actor,
            org,
            project.id,
            project.team,
            password,
            admin,
          ])
            assert.ok(!JSON.stringify(body).includes(privateValue));
          for (const a of body.alerts)
            assert.ok(
              Object.keys(a.labels).every((k) =>
                ["alertname", "severity", "instance", "job"].includes(k),
              ),
            );
        }
        const matching = messages.filter(
          ({ body }) => body.groupLabels.alertname === alert,
        );
        assert.ok(
          matching.some((m) => m.code === 503 && m.body.status === "firing"),
        );
        assert.ok(
          matching.some((m) => m.code === 200 && m.body.status === status),
          alert + " " + status,
        );
      });
    await poll(async () => {
      const { dashboard } = await get("dashboards/uid/pgarbor-projects");
      assert.equal(dashboard.panels.length, 19);
      for (const panel of dashboard.panels) {
        const { result } = await query(
          "query?query=" + encodeURIComponent(panel.targets[0].expr),
        );
        assert.equal(result.length, 1);
        const sample = {
          pgarbor_paused_orgs: "1",
          pgarbor_owner_pauses: "1",
          pgarbor_operator_pauses: "1",
          pgarbor_owner_pauses_over_day: "1",
          pgarbor_sql_runs: "15",
          pgarbor_sql_disconnects: "1",
          pgarbor_sql_failures: "12",
          pgarbor_sql_statement: "1",
          pgarbor_sql_busy: "5",
          pgarbor_sql_stopped: "3",
          pgarbor_sql_unavailable: "2",
          pgarbor_sql_unpaired: "1",
          pgarbor_sql_p95_ms: "320",
        }[panel.targets[0].expr];
        if (sample) assert.equal(result[0].value[1], sample);
        assert.ok(
          Object.keys(result[0].metric).every((k) =>
            ["__name__", "instance", "job"].includes(k),
          ),
        );
      }
      const { alerts } = await query("alerts");
      assert.deepEqual(
        alerts
          .filter((a) => a.state === "firing")
          .map((a) => a.labels.alertname)
          .sort(),
        [
          "OrganizationOwnerPauseExtended",
          "ProjectProvisioningFailed",
          "ProjectQueueStalled",
          "ServerSqlOutcomeMissing",
          "ServerSqlRunnerBusy",
          "ServerSqlRunnerUnavailable",
          "ServerSqlRunsStopped",
        ],
      );
    });
    const transientAlerts = [
      "OrganizationOwnerPauseExtended",
      "ServerSqlRunnerBusy",
      "ServerSqlRunnerUnavailable",
      "ServerSqlRunsStopped",
    ];
    for (const alert of [
      ...transientAlerts,
      "ServerSqlOutcomeMissing",
      "ProjectProvisioningFailed",
      "ProjectQueueStalled",
    ])
      await delivered(alert, "firing");
    const metrics = () =>
      compose("logs", "--no-log-prefix", "--no-color", "intake")
        .split("\n")
        .filter(Boolean)
        .map((line) => JSON.parse(line));
    await poll(async () => {
      const batches = metrics();
      assert.ok(
        batches.some(
          (m) =>
            m.code === 503 &&
            batches.some((n) => n.code === 200 && n.id === m.id),
        ),
        "Missing OTLP retry",
      );
      assert.ok(
        batches.some(
          (m) =>
            m.code === 200 &&
            m.ready === 2 &&
            m.paused === 1 &&
            m.owners === 1 &&
            m.operators === 1 &&
            m.overdue === 1 &&
            m.disconnected === 1 &&
            m.unpaired === 1 &&
            m.p95 === 320 &&
            m.busy === 5 &&
            m.stopped === 3 &&
            m.unavailable === 2 &&
            m.statement === 1,
        ),
        "Missing initial OTLP metrics",
      );
    });
    compose("stop", "-t", "1", "intake");
    const outage = Date.now();
    await finish(2, "query-finished", 38);
    await pool.query(
      "UPDATE pga_events SET at=now()-interval '16 minutes' WHERE event_id=ANY($1::uuid[])",
      [runnerIds],
    );
    await decision(org, false, "0 seconds");
    assert.deepEqual(await totals(), [1, 0, 1, 0]);
    await pool.query(
      "DELETE FROM public.pga_export_windows WHERE organization=$1",
      [org],
    );
    assert.deepEqual(await totals(), [0, 0, 0, 0]);
    worker("once");
    await poll(async () => {
      const { result } = await query("query?query=pgarbor_ready");
      assert.equal(result[0].value[1], "3");
      assert.ok(
        !(await query("alerts")).alerts.some(
          (a) => a.labels.alertname === "ProjectQueueStalled",
        ),
      );
    });
    for (const alert of [
      ...transientAlerts,
      "ServerSqlOutcomeMissing",
      "ProjectQueueStalled",
    ])
      await delivered(alert, "resolved");
    await delay(Math.max(0, 11500 - (Date.now() - outage)));
    compose("start", "intake");
    await poll(async () => {
      assert.ok(
        metrics().some(
          (m) =>
            m.code === 200 &&
            m.ready === 3 &&
            m.paused === 0 &&
            m.owners === 0 &&
            m.operators === 0 &&
            m.overdue === 0 &&
            m.unpaired === 0 &&
            m.unavailable === 0 &&
            m.busy === 0 &&
            m.stopped === 0 &&
            m.statement === 1,
        ),
        "Missing updated OTLP metrics",
      );
    });
    assert.ok(metrics().every((m) => m.code !== 400));
    console.log(
      "Datadog OTLP gauge allowlist, isolated credentials, retry and recovery passed",
    );
    compose("stop", "collector");
    const stale = async () =>
      (await query("alerts")).alerts.some(
        (a) =>
          a.labels.alertname === "ProjectMetricsStale" && a.state === "firing",
      );
    await poll(async () => assert.equal(await stale(), true));
    await delivered("ProjectMetricsStale", "firing");
    compose("start", "collector");
    await poll(async () => {
      assert.equal(await stale(), false);
      const { result } = await query("query?query=pgarbor_ready");
      assert.equal(result[0].value[1], "3");
    });
    await delivered("ProjectMetricsStale", "resolved");
    console.log(
      "Alertmanager firing, retry, resolution and label checks passed",
    );
    console.log(
      "Read-only OTel collection, Grafana panels, Prometheus alerts and queue recovery passed",
    );
  } finally {
    try {
      compose("down", "-v", "--timeout", "5");
    } finally {
      docker("network", "disconnect", name, container);
      docker("network", "rm", name);
    }
  }
}
