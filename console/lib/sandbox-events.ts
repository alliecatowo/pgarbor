// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createHash } from "node:crypto";
import type Stripe from "stripe";
import type { Pool } from "pg";
import type { Sandbox } from "./sandbox-config";
import plans from "./plans.json" with { type: "json" };

export type SandboxEvent = {
  created: string;
  action: string;
  plan: "team" | "builder";
  term: "month" | "year";
  status: string;
  ending: boolean;
};
export const scope = (binding: Sandbox["bindings"][number]) =>
  createHash("sha256")
    .update(
      JSON.stringify([
        binding.organization,
        binding.customer,
        binding.subscription,
      ]),
    )
    .digest("hex");

export async function history(
  db: Pool,
  config: Sandbox,
  org: string,
  user: string,
) {
  const binding = config.bindings.find((b) => b.organization === org);
  if (!binding) return;
  const { rows } = await db.query<SandboxEvent>(
    `SELECT created_at AS created,action,plan,term,status,cancel_at_period_end AS ending
 FROM public.pga_sandbox_events WHERE organization=$1 AND binding=$2
 AND EXISTS(SELECT FROM public.member WHERE "organizationId"=$1 AND "userId"=$3 AND role='owner')
 ORDER BY created_at DESC,received_at DESC,event_id LIMIT 10`,
    [org, scope(binding), user],
  );
  return rows;
}

const reply = (status = 204) =>
  new Response(null, { status, headers: { "Cache-Control": "no-store" } });
export async function receive(db: Pool, config: Sandbox, request: Request) {
  const signature = request.headers.get("stripe-signature");
  if (!signature) return reply(401);
  const reader = request.body?.getReader();
  if (!reader) return reply(400);
  const chunks: Uint8Array[] = [];
  let size = 0;
  while (true) {
    const { done, value } = await reader.read();
    if (done) break;
    size += value.byteLength;
    if (size > 512 * 1024) {
      await reader.cancel();
      return reply(413);
    }
    chunks.push(value);
  }
  const { default: Stripe } = await import("stripe");
  let event;
  try {
    event = Stripe.webhooks.constructEvent(
      Buffer.concat(chunks),
      signature,
      config.secret,
      300,
    );
  } catch {
    return reply(401);
  }
  if (
    event?.object !== "event" ||
    event.livemode !== false ||
    event.account ||
    event.context
  )
    return reply(400);
  if (
    event.type !== "customer.subscription.created" &&
    event.type !== "customer.subscription.updated" &&
    event.type !== "customer.subscription.deleted"
  )
    return reply();
  const sub = event.data?.object;
  const binding = config.bindings.find((b) => b.subscription === sub?.id);
  if (!binding) return reply();
  if (
    typeof event.id !== "string" ||
    !/^evt_[a-zA-Z0-9]{1,128}$/.test(event.id) ||
    !Number.isSafeInteger(event.created) ||
    event.created <= 0 ||
    event.created > Date.now() / 1000 + 300
  )
    return reply(400);
  const state = subscriptionState(sub, binding);
  if (!state) return reply(400);
  try {
    await db.query(
      `INSERT INTO public.pga_sandbox_events(event_id,organization,binding,created_at,action,plan,term,status,cancel_at_period_end)
 VALUES($1,$2,$3,to_timestamp($4),$5,$6,$7,$8,$9) ON CONFLICT(event_id) DO NOTHING`,
      [
        event.id,
        binding.organization,
        scope(binding),
        event.created,
        event.type.split(".")[2],
        state.plan,
        state.term,
        state.status,
        state.ending,
      ],
    );
    return reply();
  } catch {
    return reply(503);
  }
}

// Webhook delivery and operator reconciliation must accept the same catalog.
export function subscriptionState(
  sub: Stripe.Subscription,
  binding: Sandbox["bindings"][number],
) {
  if (
    sub?.id !== binding.subscription ||
    sub.object !== "subscription" ||
    sub.livemode !== false ||
    sub.customer !== binding.customer ||
    typeof sub.cancel_at_period_end !== "boolean" ||
    ![
      "incomplete",
      "incomplete_expired",
      "trialing",
      "active",
      "past_due",
      "canceled",
      "unpaid",
      "paused",
    ].includes(sub.status) ||
    sub.items?.has_more !== false ||
    sub.items.data?.length !== 1
  )
    return null;
  const item = sub.items.data[0];
  const price = item?.price;
  const plan = (["builder", "team"] as const).find(
    (k) => price?.product === `pgarbor_${k}_v1`,
  );
  const term: string | undefined = price?.recurring?.interval;
  if (
    !plan ||
    (term !== "month" && term !== "year") ||
    price.object !== "price" ||
    price.active !== true ||
    price.livemode !== false ||
    price.currency !== "usd" ||
    price.lookup_key !== price.product + "_" + term ||
    price.unit_amount !== plans[plan][term] ||
    price.recurring?.interval_count !== 1 ||
    price.recurring.usage_type !== "licensed" ||
    item.quantity !== 1
  )
    return null;
  return { plan, term, status: sub.status, ending: sub.cancel_at_period_end };
}
