// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import Stripe from "stripe";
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
