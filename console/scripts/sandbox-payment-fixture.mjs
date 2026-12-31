// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export function paymentFixture(invoice, customer, amount) {
  const shared = {
    customer,
    livemode: false,
    amount,
    currency: "usd",
    status: "succeeded",
  };
  const intent = {
    ...shared,
    object: "payment_intent",
    id: "pi_" + invoice.slice(3),
    amount_received: amount,
    latest_charge: {
      ...shared,
      object: "charge",
      balance_transaction: "txn_" + invoice.slice(3),
      id: "ch_" + invoice.slice(3),
      payment_intent: "pi_" + invoice.slice(3),
      amount_captured: amount,
      paid: true,
      captured: true,
      disputed: false,
      refunded: false,
      amount_refunded: 0,
    },
  };
  return {
    object: "list",
    has_more: false,
    data: [
      {
        object: "invoice_payment",
        invoice,
        livemode: false,
        amount_paid: amount,
        amount_requested: amount,
        status: "paid",
        currency: "usd",
        payment: { type: "payment_intent", payment_intent: intent },
      },
    ],
  };
}

export function balanceFixture(id, amount) {
  return {
    id,
    object: "balance_transaction",
    source: "ch_" + id.slice(4),
    currency: "usd",
    type: "charge",
    amount,
    fee: 75,
    net: amount - 75,
    available_on: 1800000000,
    status: "available",
  };
}
