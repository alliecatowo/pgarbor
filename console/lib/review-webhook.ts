// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { verify } from "@octokit/webhooks-methods";
import type { Pool } from "pg";
import { numeric, inspectPull, type Pin } from "./review-github.ts";
import { policy } from "./reviews.ts";

const reply = (status = 204) =>
  new Response(null, { status, headers: { "Cache-Control": "no-store" } });
export async function webhook(
  pool: Pool,
  request: Request,
  lookup = fetch,
  settings: Record<string, string | undefined> = process.env,
) {
  const secret = settings.PGARBOR_REVIEW_WEBHOOK_SECRET;
  if (!secret || secret.length < 32) return reply(404);
  const signature = request.headers.get("x-hub-signature-256");
  const delivery = request.headers.get("x-github-delivery");
  if (!signature || !/^sha256=[a-f0-9]{64}$/.test(signature)) return reply(401);
  if (
    !delivery ||
    !/^([a-f0-9]{8}-)([a-f0-9]{4}-){3}[a-f0-9]{12}$/i.test(delivery)
  )
    return reply(400);
  const reader = request.body?.getReader();
  if (!reader) return reply(400);
  const chunks: Uint8Array[] = [];
  let size = 0;
  while (true) {
    const { value, done } = await reader.read();
    if (done) break;
    size += value.byteLength;
    if (size > 1024 * 1024) {
      await reader.cancel();
      return reply(413);
    }
    chunks.push(value);
  }
  let payload;
  try {
    const raw = new TextDecoder("utf-8", {
      fatal: true,
      ignoreBOM: true,
    }).decode(Buffer.concat(chunks));
    if (!raw || !(await verify(secret, raw, signature))) return reply(401);
    if (request.headers.get("x-github-event") !== "pull_request")
      return reply();
    payload = JSON.parse(raw);
  } catch {
    return reply(400);
  }
  if (!["closed", "synchronize"].includes(payload?.action)) return reply();
  const number = payload.number;
  const repo = payload.repository;
  const installation_id = String(payload.installation?.id);
  if (
    !numeric(installation_id) ||
    !Number.isSafeInteger(number) ||
    number < 1 ||
    typeof repo?.full_name !== "string" ||
    !numeric(String(repo.id)) ||
    !numeric(String(repo.owner?.id)) ||
    payload.pull_request?.base?.repo?.id !== repo.id ||
    payload.pull_request.number !== number
  )
    return reply(400);
  const pin: Pin = {
    repository: repo.full_name.toLowerCase(),
    repository_id: String(repo.id),
    repository_owner_id: String(repo.owner.id),
    installation_id,
    number,
    sha: "",
  };
  const ids = [installation_id, delivery];
  // Delivery headers are only for deduplication. Trust the signed body and
  // current operator policy for tenant selection, then confirm the live head.
  const candidates = await pool.query<{
    id: string;
    team: string;
    org: string;
    pins: Pin[];
    active: boolean;
  }>(
    `SELECT r.id,r.team,r.pins,t."organizationId" AS org,
 EXISTS(SELECT FROM public.pga_enabled_teams e WHERE e.team=r.team AND e.organization=t."organizationId") AS active
 FROM pga_reviews r JOIN "team" t ON t.id=r.team
 WHERE r.pins @> $1::jsonb AND r.expires>now()
 AND NOT EXISTS (SELECT 1 FROM pga_review_deliveries WHERE installation=$2 AND delivery=$3)`,
    [JSON.stringify([{ ...pin, sha: undefined }]), ...ids],
  );
  const enabled = new Set(settings.PGARBOR_PROJECT_TEAMS?.split(/\s+/));
  const matches = candidates.rows.filter((row) => {
    if (!row.active && !enabled.has(row.team)) return false;
    const rule = policy(row.team, row.org, settings).get(pin.repository);
    return (
      rule?.installation_id === installation_id &&
      rule.repository_id === pin.repository_id &&
      rule.repository_owner_id === pin.repository_owner_id
    );
  });
  if (!matches.length) return reply();
  let current;
  try {
    current = await inspectPull(pin, lookup, settings);
    if (!current) return reply(503);
  } catch {
    return reply(503);
  }
  const stale = matches.filter((row) =>
    row.pins.some(
      (p) =>
        p.repository === pin.repository &&
        p.number === number &&
        (!current.open || p.sha !== current.sha),
    ),
  );
  // Only retire IDs seen before the network call. The receipt, deletion and
  // audit are one statement, including for simultaneous redeliveries.
  await pool.query(
    `WITH receipt AS (
 INSERT INTO pga_review_deliveries(installation,delivery) VALUES ($1,$2)
 ON CONFLICT DO NOTHING RETURNING delivery
 ), retired AS (
 DELETE FROM pga_reviews WHERE id=ANY($3::uuid[]) AND EXISTS(SELECT FROM receipt)
 RETURNING team,project
 ) INSERT INTO pga_events(team,project,actor,action)
 SELECT team,project,$4,'review-stale' FROM retired`,
    [...ids, stale.map((r) => r.id), "github-app:" + installation_id],
  );
  return reply();
}
