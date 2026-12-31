// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { paymentFixture, balanceFixture } from "./sandbox-payment-fixture.mjs";
import { checkPayments } from "./sandbox-payments.mjs";
import assert from "node:assert/strict";
import { cycleCheck } from "./sandbox-invoice.mjs";

for (const [term, amount, dates] of [
  ["month", 1200, ["2024-01-31", "2024-02-29", "2024-03-31", "2024-04-30"]],
  ["year", 12000, ["2024-02-29", "2025-02-28", "2026-02-28", "2027-02-28"]],
]) {
  const state = { plan: "builder", term };
  const times = dates.map((date) => Date.parse(date) / 1000);
  const item = {
    id: "si_example",
    price: { id: "price_example", product: "pgarbor_builder_v1" },
    current_period_start: times[2],
    current_period_end: times[3],
  };
  const data = [2, 1, 0].map((i) => ({
    id: "in_example" + i,
    object: "invoice",
    livemode: false,
    customer: "cus_example",
    parent: {
      type: "subscription_details",
      subscription_details: { subscription: "sub_example" },
    },
    billing_reason: i ? "subscription_cycle" : "subscription_create",
    currency: "usd",
    status: "paid",
    attempt_count: i + 1,
    amount_paid: amount,
    amount_due: amount,
    amount_remaining: 0,
    subtotal: amount,
    total: amount,
    starting_balance: 0,
    ending_balance: 0,
    pre_payment_credit_notes_amount: 0,
    post_payment_credit_notes_amount: 0,
    lines: {
      has_more: false,
      data: [
        {
          object: "line_item",
          livemode: false,
          amount,
          currency: "usd",
          quantity: 1,
          period: { start: times[i], end: times[i + 1] },
          parent: {
            type: "subscription_item_details",
            subscription_item_details: {
              subscription: "sub_example",
              subscription_item: item.id,
              invoice_item: null,
              proration: false,
            },
          },
          pricing: {
            type: "price_details",
            price_details: {
              price: item.price.id,
              product: item.price.product,
            },
          },
        },
      ],
    },
  }));
  const sub = {
    id: "sub_example",
    customer: "cus_example",
    latest_invoice: data[0],
    items: { data: [item] },
  };
  const check = (rows, has_more = false) =>
    cycleCheck(sub, state, { object: "list", data: rows, has_more });
  const [last, middle, first] = data;
  const change = (patch) => check([last, { ...middle, ...patch }, first]);
  assert.equal(check(data, true).result, "incomplete_history");
  assert.equal(check([last]).result, "missing_renewal");
  assert.equal(check([last, first]).result, "review_invoice");
  assert.equal(change({ id: last.id }).result, "review_history");
  assert.equal(change({ customer: "cus_other" }).result, "invalid_invoice");
  assert.equal(change({ livemode: true }).result, "invalid_invoice");
  assert.equal(change({ total: amount - 1 }).result, "invoice_amount_mismatch");
  assert.equal(
    change({ post_payment_credit_notes_amount: 1 }).result,
    "invoice_amount_mismatch",
  );
  assert.equal(
    check([{ ...last, id: "in_different" }, middle, first]).result,
    "history_changed",
  );
  const failed = change({
    status: "open",
    amount_paid: 0,
    amount_remaining: amount,
  });
  assert.equal(failed.result, "invoice_unsettled");
  assert.equal(failed.period, 2);
  const paid = check(data);
  assert.equal(paid.result, "match");
  assert.equal(paid.totalCents, 3 * amount);
  assert.deepEqual(
    paid.periods.map((p) => p.attempts),
    [1, 2, 3],
  );
  assert.ok(!JSON.stringify(paid).includes("_example"));
  const verify = (mutate = () => {}, refunds = [], balance) =>
    checkPayments(
      sub.customer,
      { data },
      paid,
      (id) => {
        const list = paymentFixture(id, sub.customer, amount);
        if (id === middle.id)
          mutate(
            list.data[0].payment.payment_intent.latest_charge,
            list.data[0],
            list,
          );
        return list;
      },
      () => ({ object: "list", has_more: false, data: refunds }),
      balance,
    );
  const settle = (patch = {}, mutate) =>
    verify(mutate, [], (id) => ({
      ...balanceFixture(id, amount),
      ...(id === "txn_example1" ? patch : {}),
    }));
  const settled = await settle();
  assert.equal(settled.result, "match");
  assert.equal(settled.balance.availableNetCents, 3 * amount - 225);
  assert.equal(settled.balance.feeCents, 225);
  assert.equal(settled.balance.pendingNetCents, 0);
  assert.ok(!JSON.stringify(settled).includes("_example"));
  const pending = await settle({ status: "pending" });
  assert.equal(pending.result, "balance_pending");
  assert.equal(pending.balance.pendingNetCents, amount - 75);
  assert.equal(pending.balance.availableNetCents, 2 * (amount - 75));
  for (const patch of [
    { fee: -1 },
    { fee: 1.5 },
    { id: "txn_other" },
    { amount: 0 },
    { currency: "eur" },
    { net: 0 },
    { source: "ch_other" },
    { status: "unknown" },
    { available_on: null },
    { type: "refund" },
  ]) {
    assert.deepEqual(await settle(patch), {
      result: "review_balance",
      period: 2,
    });
  }
  assert.deepEqual(await settle({}, (c) => (c.balance_transaction = null)), {
    result: "balance_pending",
    period: 2,
  });
  assert.deepEqual(
    await settle({}, (c) => (c.balance_transaction = "txn_example0")),
    { result: "review_balance", period: 2 },
  );
  assert.equal(
    (await settle({}, (c) => (c.disputed = true))).result,
    "disputed_charge",
  );
  const complete = await verify();
  assert.equal(complete.checkedCharges, 3);
  assert.ok(!JSON.stringify(complete).includes("_example"));
  for (const patch of [
    { customer: "cus_other" },
    { livemode: true },
    { captured: false },
    { amount_captured: 1 },
    { payment_intent: "pi_other" },
    { id: "ch_example0" },
    { disputed: null },
  ]) {
    const issue = await verify((charge) => Object.assign(charge, patch));
    assert.deepEqual(issue, { result: "review_payment", period: 2 });
  }
  assert.equal(
    (await verify((c) => (c.disputed = true))).result,
    "disputed_charge",
  );
  assert.equal(
    (await verify((c) => (c.amount_refunded = 1))).result,
    "refunded_charge",
  );
  assert.equal(
    (await verify(undefined, [{ status: "pending" }])).result,
    "review_refunds",
  );
  assert.equal(
    (await verify((c, row) => (row.invoice = "in_other"))).result,
    "review_payment",
  );
  assert.equal(
    (await verify((c, row) => (row.payment.type = "payment_record"))).result,
    "review_payment",
  );
  assert.equal(
    (await verify((c, row, list) => (list.has_more = true))).result,
    "review_payment",
  );
  assert.equal(
    (await verify((c, row, list) => list.data.push(row))).result,
    "review_payment",
  );
}
console.log(
  "Calendar periods, scope, retries, continuity, redaction, pending balances, fees and incomplete invoice history passed",
);
