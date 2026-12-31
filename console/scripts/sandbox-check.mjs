// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { paymentFixture, balanceFixture } from "./sandbox-payment-fixture.mjs";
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
[ -z "$PGARBOR_TENANTS$STRIPE_API_KEY" ] || exit 3
for i in 0 1; do
  if [ "$*" = "balance_transactions retrieve txn_example$i --color off --stripe-version 2026-12-16.endive" ]; then
    cat "$HOME/balance$i"
    exit $?
  fi
  if [ "$*" = "invoice_payments list --invoice in_example$i --limit 2 --expand data.payment.payment_intent.latest_charge --color off --stripe-version 2026-12-16.endive" ]; then
    cat "$HOME/payment$i"
    exit $?
  fi
  if [ "$*" = "refunds list --charge ch_example$i --limit 1 --color off --stripe-version 2026-12-16.endive" ]; then
    echo '{"object":"list","has_more":false,"data":[]}'
    exit 0
  fi
done
if [ "$*" = "invoices list --customer cus_pgarborTest --subscription sub_pgarborTest --limit 100 --color off --stripe-version 2026-12-16.endive" ]; then
  cat "$HOME/history"
  exit $?
fi
[ "$*" = "subscriptions retrieve sub_pgarborTest --color off" ] ||
[ "$*" = "subscriptions retrieve sub_pgarborTest --color off --expand latest_invoice --stripe-version 2026-12-16.endive" ] || exit 2
cat "$HOME/reply"
`,
      { mode: 0o700 },
    );
    const run = (value, code, invoices = false) => {
      writeFileSync(join(dir, "reply"), value);
      const child = spawnSync(
        process.execPath,
        [
          "scripts/sandbox-reconcile.mjs",
          ...(typeof invoices === "string"
            ? ["reconcile-" + invoices]
            : invoices
              ? ["reconcile-invoices"]
              : []),
        ],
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
      return invoices ? result.checks[0] : result.checks[0].result;
    };
    assert.equal(run(JSON.stringify(canceled), 0), "match");
    assert.equal(run(JSON.stringify(subscription), 1), "drift");
    const period = { start: now - 31536000, end: now };
    const item = {
      id: "si_test",
      quantity: 1,
      price: { ...price, id: "price_test" },
      current_period_start: period.start,
      current_period_end: period.end,
    };
    const source = {
      subscription: binding.subscription,
      subscription_item: item.id,
      proration: false,
      invoice_item: null,
    };
    const line = {
      object: "line_item",
      livemode: false,
      amount: 29000,
      currency: "usd",
      quantity: 1,
      period,
      parent: {
        type: "subscription_item_details",
        subscription_item_details: source,
      },
      pricing: {
        type: "price_details",
        price_details: { price: item.price.id, product: price.product },
      },
    };
    const invoice = {
      object: "invoice",
      livemode: false,
      customer: binding.customer,
      parent: {
        type: "subscription_details",
        subscription_details: { subscription: binding.subscription },
      },
      billing_reason: "subscription_cycle",
      currency: "usd",
      lines: { has_more: false, data: [line] },
      status: "paid",
      attempt_count: 2,
      amount_paid: 29000,
      amount_due: 29000,
      amount_remaining: 0,
      subtotal: 29000,
      total: 29000,
      starting_balance: 0,
      ending_balance: 0,
      pre_payment_credit_notes_amount: 0,
      post_payment_credit_notes_amount: 0,
      hosted_invoice_url: "do-not-trust",
    };
    const check = (latest_invoice, code = 1) =>
      run(
        JSON.stringify({
          ...canceled,
          items: { has_more: false, data: [item] },
          latest_invoice,
        }),
        code,
        true,
      );
    const boundaries = [2024, 2025, 2026].map(
      (year) => Date.UTC(year, 0, 1) / 1000,
    );
    const cycles = [1, 0].map((i) => ({
      ...invoice,
      id: "in_example" + i,
      billing_reason: i ? "subscription_cycle" : "subscription_create",
      lines: {
        has_more: false,
        data: [
          { ...line, period: { start: boundaries[i], end: boundaries[i + 1] } },
        ],
      },
    }));
    const checkCycle = (data, code, mode = "cycles") => {
      writeFileSync(
        join(dir, "history"),
        JSON.stringify({ object: "list", has_more: false, data }),
      );
      return run(
        JSON.stringify({
          ...canceled,
          items: {
            has_more: false,
            data: [
              {
                ...item,
                current_period_start: boundaries[1],
                current_period_end: boundaries[2],
              },
            ],
          },
          latest_invoice: cycles[0],
        }),
        code,
        mode,
      );
    };
    assert.equal(checkCycle(cycles, 0).totalCents, 58000);
    for (const i of [0, 1])
      writeFileSync(
        join(dir, "payment" + i),
        JSON.stringify(
          paymentFixture("in_example" + i, binding.customer, 29000),
        ),
      );
    assert.equal(checkCycle(cycles, 0, "payments").checkedCharges, 2);
    for (const i of [0, 1])
      writeFileSync(
        join(dir, "balance" + i),
        JSON.stringify(balanceFixture("txn_example" + i, 29000)),
      );
    const balanced = checkCycle(cycles, 0, "balances");
    assert.equal(balanced.balance.availableNetCents, 57850);
    assert.equal(balanced.balance.feeCents, 150);
    writeFileSync(
      join(dir, "balance1"),
      JSON.stringify({
        ...balanceFixture("txn_example1", 29000),
        status: "pending",
      }),
    );
    const pendingBalance = checkCycle(cycles, 1, "balances");
    assert.equal(pendingBalance.result, "balance_pending");
    assert.equal(pendingBalance.balance.pendingNetCents, 28925);
    console.log("Scoped sandbox balance fees and pending net checks passed");
    const reversed = paymentFixture("in_example0", binding.customer, 29000);
    reversed.data[0].payment.payment_intent.latest_charge.amount_refunded = 100;
    writeFileSync(join(dir, "payment0"), JSON.stringify(reversed));
    assert.equal(checkCycle(cycles, 1, "payments").result, "refunded_charge");
    console.log("Scoped sandbox charge and refund lookups passed");
    assert.equal(
      checkCycle(
        [
          cycles[0],
          {
            ...cycles[1],
            status: "uncollectible",
            amount_paid: 0,
            amount_remaining: 29000,
          },
        ],
        1,
      ).result,
      "invoice_unsettled",
    );
    const paid = check(invoice, 0);
    assert.equal(paid.result, "match");
    assert.deepEqual(paid.invoice, {
      status: "paid",
      attempts: 2,
      expectedCents: 29000,
      ...period,
    });
    assert.equal(check(null).result, "no_invoice");
    for (const patch of [
      { livemode: true },
      { customer: "cus_other" },
      { parent: null },
    ])
      assert.equal(check({ ...invoice, ...patch }).result, "invalid_invoice");
    for (const patch of [
      { total: 1 },
      { post_payment_credit_notes_amount: 1 },
      { amount_remaining: 1 },
    ])
      assert.equal(
        check({ ...invoice, ...patch }).result,
        "invoice_amount_mismatch",
      );
    for (const status of ["open", "uncollectible", "void"])
      assert.equal(
        check({ ...invoice, status, amount_paid: 0, amount_remaining: 29000 })
          .result,
        "invoice_unsettled",
      );
    for (const data of [
      [line, line],
      [{ ...line, period: { ...period, start: 1 } }],
      [
        {
          ...line,
          parent: {
            ...line.parent,
            subscription_item_details: { ...source, proration: true },
          },
        },
      ],
    ])
      assert.equal(
        check({ ...invoice, lines: { has_more: false, data } }).result,
        "review_invoice",
      );
    console.log(
      "Sandbox invoice amounts, period, retries, unsettled states and customer isolation passed",
    );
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
