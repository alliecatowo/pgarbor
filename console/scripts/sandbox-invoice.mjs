// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import plans from "../lib/plans.json" with { type: "json" };

// Only compare a single ordinary subscription period at the catalog price.
// Never print Stripe objects, IDs, descriptions, links or metadata.
export function invoiceCheck(subscription, state) {
  const invoice = subscription.latest_invoice;
  if (invoice === null) return { result: "no_invoice" };
  const item = subscription.items.data[0];
  const expected = plans[state.plan][state.term];
  if (
    invoice?.object !== "invoice" ||
    invoice.livemode !== false ||
    invoice.customer !== subscription.customer ||
    invoice.parent?.type !== "subscription_details" ||
    invoice.parent.subscription_details?.subscription !== subscription.id ||
    !["draft", "open", "void", "uncollectible", "paid"].includes(
      invoice.status,
    ) ||
    !Number.isSafeInteger(invoice.attempt_count) ||
    invoice.attempt_count < 0
  )
    return { result: "invalid_invoice" };
  const summary = {
    status: invoice.status,
    attempts: invoice.attempt_count,
    expectedCents: expected,
  };
  const line = invoice.lines?.data?.[0];
  const source = line?.parent?.subscription_item_details;
  const pricing = line?.pricing?.price_details;
  if (
    !["subscription_create", "subscription_cycle"].includes(
      invoice.billing_reason,
    ) ||
    invoice.currency !== "usd" ||
    invoice.lines?.has_more !== false ||
    !Array.isArray(invoice.lines.data) ||
    invoice.lines.data.length !== 1 ||
    line?.object !== "line_item" ||
    line.livemode !== false ||
    line.currency !== "usd" ||
    line.quantity !== 1 ||
    line.parent?.type !== "subscription_item_details" ||
    source?.invoice_item !== null ||
    source.proration !== false ||
    source.subscription !== subscription.id ||
    !/^si_[A-Za-z0-9]+$/.test(item.id) ||
    source.subscription_item !== item.id ||
    line.pricing?.type !== "price_details" ||
    pricing?.product !== item.price.product ||
    !/^price_[A-Za-z0-9]+$/.test(item.price.id) ||
    pricing.price !== item.price.id ||
    !Number.isSafeInteger(item.current_period_start) ||
    item.current_period_start <= 0 ||
    !Number.isSafeInteger(item.current_period_end) ||
    item.current_period_end <= item.current_period_start ||
    line.period?.start !== item.current_period_start ||
    line.period.end !== item.current_period_end
  )
    return { result: "review_invoice", invoice: summary };
  const invoiceSummary = {
    ...summary,
    start: item.current_period_start,
    end: item.current_period_end,
  };
  if (
    line.amount !== expected ||
    invoice.subtotal !== expected ||
    invoice.total !== expected ||
    invoice.amount_due !== expected ||
    invoice.pre_payment_credit_notes_amount !== 0 ||
    invoice.post_payment_credit_notes_amount !== 0 ||
    invoice.starting_balance !== 0 ||
    invoice.ending_balance !== 0 ||
    !Number.isSafeInteger(invoice.amount_paid) ||
    invoice.amount_paid < 0 ||
    invoice.amount_paid > expected ||
    invoice.amount_remaining !== expected - invoice.amount_paid
  )
    return { result: "invoice_amount_mismatch", invoice: invoiceSummary };
  if (invoice.status !== "paid" || invoice.amount_paid !== expected)
    return { result: "invoice_unsettled", invoice: invoiceSummary };
  return { result: "match", invoice: invoiceSummary };
}
