// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { randomBytes } from "node:crypto";
import { execFileSync } from "node:child_process";
import { setTimeout as delay } from "node:timers/promises";
import assert from "node:assert/strict";
import { Pool } from "pg";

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
     unnest(ARRAY[interval '5 min',interval '4 min',interval '3 min',interval '16 min']) age
     RETURNING event_id`,
    [project.team, project.id, actor],
  );
  const finish = (index, action, ms) =>
    pool.query(
      `INSERT INTO pga_events(team,project,actor,action,query_start,query_ms)
     VALUES($1,$2,$3,$4,$5,$6)`,
      [project.team, project.id, actor, action, starts[index].event_id, ms],
    );
  await finish(0, "query-finished", 75);
  await finish(1, "query-failed", 320);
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
          PGARBOR_GRAFANA_PORT: "0",
          GF_SECURITY_ADMIN_PASSWORD: admin,
        },
      },
    ).trim();
  docker("network", "create", "--internal", name);
  try {
    docker("network", "connect", "--alias", "control", name, container);
    compose("up", "-d", "--wait");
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
      assert.equal(dashboard.panels.length, 10);
      for (const panel of dashboard.panels) {
        const { result } = await query(
          "query?query=" + encodeURIComponent(panel.targets[0].expr),
        );
        assert.equal(result.length, 1);
        const sample = {
          pgarbor_sql_runs: "3",
          pgarbor_sql_failures: "1",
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
          "ProjectProvisioningFailed",
          "ProjectQueueStalled",
          "ServerSqlOutcomeMissing",
        ],
      );
    });
    for (const alert of [
      "ServerSqlOutcomeMissing",
      "ProjectProvisioningFailed",
      "ProjectQueueStalled",
    ])
      await delivered(alert, "firing");
    await finish(2, "query-finished", 38);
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
    for (const alert of ["ServerSqlOutcomeMissing", "ProjectQueueStalled"])
      await delivered(alert, "resolved");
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
