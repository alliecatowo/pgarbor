// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// Input invoices have already passed cycleCheck. Accept only one full
// PaymentIntent per period. Return no customer data or provider identifiers.
function complete(list, length) {
  return (
    list?.object === "list" &&
    list.has_more === false &&
    Array.isArray(list.data) &&
    list.data.length === length
  );
}

export async function checkPayments(
  customer,
  history,
  cycle,
  payments,
  refunds,
) {
  const seen = new Set();
  let period = 0;
  for (const invoice of [...history.data].reverse()) {
    const amount = cycle.periods[period++].expectedCents;
    const list = await payments(invoice.id);
    if (!complete(list, 1)) return { result: "review_payment", period };
    const row = list.data[0];
    const intent = row?.payment?.payment_intent;
    const charge = intent?.latest_charge;
    if (
      row?.object !== "invoice_payment" ||
      row.livemode !== false ||
      row.invoice !== invoice.id ||
      row.status !== "paid" ||
      row.currency !== "usd" ||
      row.amount_paid !== amount ||
      row.amount_requested !== amount ||
      row.payment?.type !== "payment_intent" ||
      intent?.object !== "payment_intent" ||
      intent.livemode !== false ||
      intent.customer !== customer ||
      intent.currency !== "usd" ||
      intent.status !== "succeeded" ||
      intent.amount !== amount ||
      intent.amount_received !== amount ||
      typeof intent.id !== "string" ||
      !/^pi_[A-Za-z0-9]+$/.test(intent.id) ||
      charge?.object !== "charge" ||
      charge.livemode !== false ||
      charge.payment_intent !== intent.id ||
      charge.customer !== customer ||
      typeof charge.id !== "string" ||
      !/^ch_[A-Za-z0-9]+$/.test(charge.id) ||
      charge.currency !== "usd" ||
      charge.status !== "succeeded" ||
      charge.paid !== true ||
      charge.captured !== true ||
      charge.amount !== amount ||
      charge.amount_captured !== amount ||
      seen.has(intent.id) ||
      seen.has(charge.id)
    )
      return { result: "review_payment", period };
    seen.add(intent.id);
    seen.add(charge.id);
    if (charge.disputed === true) return { result: "disputed_charge", period };
    if (
      charge.disputed !== false ||
      typeof charge.refunded !== "boolean" ||
      !Number.isSafeInteger(charge.amount_refunded) ||
      charge.amount_refunded < 0 ||
      charge.amount_refunded > amount
    )
      return { result: "review_payment", period };
    if (charge.refunded || charge.amount_refunded > 0)
      return {
        result: "refunded_charge",
        period,
        refundedCents: charge.amount_refunded,
      };
    // Also catch pending or failed refund attempts with a zero refunded total.
    if (!complete(await refunds(charge.id), 0))
      return { result: "review_refunds", period };
  }
  return { ...cycle, checkedCharges: period };
}
