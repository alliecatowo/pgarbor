// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import Stripe from "stripe";
import { compareBinding } from "./sandbox-reconcile.mjs";
import { spawnSync } from "node:child_process";
import { mkdtempSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { randomBytes } from "node:crypto";
import { sandboxConfig } from "../lib/sandbox-config.ts";

export function sandboxFixture(organization) {
  const config = JSON.stringify({
    secret: "whsec_" + randomBytes(32).toString("hex"),
    bindings: [
      {
        organization,
        customer: "cus_pgarborTest",
        subscription: "sub_pgarborTest",
      },
    ],
  });
  const seen = new Set();
  sandboxConfig(config, seen);
  assert.throws(() => sandboxConfig(config, seen));
  return config;
}

export async function exerciseBilling(request, origin, other, config, admin) {
  const {
    secret,
    bindings: [binding],
  } = JSON.parse(config);
  const now = Math.floor(Date.now() / 1000);
  const price = {
    object: "price",
    active: true,
    livemode: false,
    product: "pgarbor_team_v1",
    lookup_key: "pgarbor_team_v1_year",
    currency: "usd",
    unit_amount: 29000,
    recurring: { interval: "year", interval_count: 1, usage_type: "licensed" },
  };
  const subscription = {
    object: "subscription",
    id: binding.subscription,
    customer: binding.customer,
    livemode: false,
    status: "active",
    cancel_at_period_end: false,
    items: { data: [{ price, quantity: 1 }], has_more: false },
    metadata: { organization: "do-not-trust" },
  };
  const send = async (
    change = {},
    sub = {},
    host = origin,
    key = secret,
    timestamp = now,
  ) => {
    const payload = JSON.stringify({
      id: "evt_update",
      object: "event",
      created: now - 10,
      livemode: false,
      type: "customer.subscription.updated",
      data: { object: { ...subscription, ...sub } },
      ...change,
    });
    const signature = Stripe.webhooks.generateTestHeaderString({
      payload,
      secret: key,
      timestamp,
    });
    return (
      await request.post(host + "/api/stripe/sandbox", {
        headers: {
          "content-type": "application/json",
          "stripe-signature": signature,
        },
        data: payload,
      })
    ).status();
  };
  assert.equal(await send({}, {}, other), 404);
  assert.equal(await send({}, {}, origin, "wrong"), 401);
  assert.equal(await send({}, {}, origin, secret, now - 600), 401);
  assert.equal(await send({ livemode: true }), 400);
  assert.equal(await send({}, { livemode: true }), 400);
  assert.equal(await send({}, { customer: "cus_unrelated" }), 400);
  assert.equal(await send({}, { id: "sub_unrelated" }), 204);
  assert.equal(
    await send(
      {},
      {
        items: {
          has_more: false,
          data: [{ quantity: 1, price: { ...price, unit_amount: 1 } }],
        },
      },
    ),
    400,
  );
  const events = async () =>
    (await admin.query("SELECT * FROM pga_sandbox_events ORDER BY created_at"))
      .rows;
  assert.equal((await events()).length, 0);
  const missing = await compareBinding(admin, binding, () => assert.fail());
  assert.equal(missing.result, "no_event");
  assert.deepEqual(await Promise.all([send(), send()]), [204, 204]);
  assert.equal(
    await send(
      { id: "evt_cancel", created: now, type: "customer.subscription.deleted" },
      { status: "canceled" },
    ),
    204,
  );
  assert.equal(
    await send(
      {
        id: "evt_create",
        created: now - 20,
        type: "customer.subscription.created",
      },
      { status: "trialing" },
    ),
    204,
  );
  const canceled = { ...subscription, status: "canceled" };
  const compare = async (change) =>
    compareBinding(admin, binding, () => ({ ...canceled, ...change }));
  assert.equal(
    (await compare({ livemode: true })).result,
    "invalid_subscription",
  );
  assert.equal(
    (await compare({ customer: "cus_other" })).result,
    "invalid_subscription",
  );
  assert.equal(
    (await compare({ id: "sub_other" })).result,
    "invalid_subscription",
  );
  const builder = {
    ...price,
    lookup_key: "pgarbor_builder_v1_month",
    product: "pgarbor_builder_v1",
    unit_amount: 1200,
    recurring: { ...price.recurring, interval: "month" },
  };
  const drift = await compare({
    status: "active",
    cancel_at_period_end: true,
    items: { data: [{ quantity: 1, price: builder }], has_more: false },
  });
  assert.deepEqual(drift.differences, ["plan", "term", "status", "ending"]);
  assert.equal(drift.result, "drift");
  const client = await admin.connect();
  try {
    await client.query("BEGIN");
    const conflict = await compareBinding(client, binding, async () => {
      await client.query(`INSERT INTO pga_sandbox_events (event_id,organization,binding,created_at,action,plan,term,status,cancel_at_period_end)
        SELECT 'evt_conflict',organization,binding,created_at,'updated',plan,term,'active',false FROM pga_sandbox_events WHERE event_id='evt_cancel'`);
      return canceled;
    });
    assert.equal(conflict.result, "changed_during_check");
    assert.equal(
      (await compareBinding(client, binding, () => assert.fail())).result,
      "ambiguous",
    );
  } finally {
    await client.query("ROLLBACK");
    client.release();
  }
  // The test CLI sees only the synthetic subscription and an isolated HOME.
  const dir = mkdtempSync(join(tmpdir(), "sandbox-lookup-"));
  try {
    const cli = join(dir, "stripe");
    writeFileSync(
      cli,
      `#!/bin/sh
[ "$*" = "subscriptions retrieve sub_pgarborTest --color off" ] || exit 2
[ -z "$PGARBOR_TENANTS$STRIPE_API_KEY" ] || exit 3
cat "$HOME/reply"
`,
      { mode: 0o700 },
    );
    const run = (value, code) => {
      writeFileSync(join(dir, "reply"), value);
      const child = spawnSync(
        process.execPath,
        ["scripts/sandbox-reconcile.mjs"],
        {
          env: {
            HOME: dir,
            PATH: dir + ":/usr/bin:/bin",
            PGARBOR_TENANTS: process.env.PGARBOR_TENANTS,
            STRIPE_API_KEY: "must-not-forward",
          },
          encoding: "utf8",
          timeout: 15000,
        },
      );
      assert.equal(child.status, code);
      for (const value of [
        binding.subscription,
        binding.customer,
        secret,
        binding.organization,
        "do-not-trust",
      ])
        assert.ok(!(child.stdout + child.stderr).includes(value));
      const result = JSON.parse(child.stdout);
      assert.equal(result.ok, code === 0);
      assert.equal(result.checks.length, 1);
      return result.checks[0].result;
    };
    assert.equal(run(JSON.stringify(canceled), 0), "match");
    assert.equal(run(JSON.stringify(subscription), 1), "drift");
    assert.equal(run("do-not-trust", 1), "lookup_failed");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
  console.log(
    "Sandbox reconciliation, conflicting timestamps, concurrent delivery, redaction and CLI exit codes passed",
  );
  const rows = await events();
  assert.deepEqual(
    rows.map((e) => e.status),
    ["trialing", "active", "canceled"],
  );
  assert.ok(rows.every((e) => e.organization === binding.organization));
  for (const value of [
    secret,
    binding.customer,
    binding.subscription,
    "do-not-trust",
  ])
    assert.ok(!JSON.stringify(rows).includes(value));
  console.log(
    "Signed sandbox subscription events, idempotent replay, isolation and price checks passed",
  );
}
