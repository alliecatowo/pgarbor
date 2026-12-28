// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import type { Pool } from "pg";

export type PauseState = {
  operator: boolean;
  stack: boolean;
  changes: { revision: number; paused: boolean; at: string; mine: boolean }[];
};
const headers = { "Cache-Control": "private, no-store", Vary: "Cookie" };
const reject = (status: number) => new Response(null, { status, headers });

export async function ownerPause(
  pool: Pool,
  org: string,
  user: string,
  request: Request,
  origin: string,
  stack: boolean,
) {
  const write = request.method === "PUT";
  if (!write && request.method !== "GET") return reject(405);
  const mode = request.headers.get("x-pgarbor-mode");
  const revision = request.headers.get("x-pgarbor-revision");
  if (write) {
    if (request.headers.get("origin") !== origin) return reject(403);
    if (
      (mode !== "pause" && mode !== "resume") ||
      !revision ||
      !/^(0|[1-9][0-9]{0,9})$/.test(revision)
    )
      return reject(400);
  }
  const db = await pool.connect();
  let committed = false;
  try {
    await db.query("BEGIN ISOLATION LEVEL READ COMMITTED");
    await db.query("SET LOCAL lock_timeout = '5s'");
    // Hold membership through commit and take the same organization lock as
    // operator changes. Admissions use FOR SHARE and read in a fresh statement.
    if (
      !(
        await db.query(
          `SELECT FROM public.member WHERE "organizationId"=$1 AND "userId"=$2 AND role='owner' FOR SHARE`,
          [org, user],
        )
      ).rowCount
    )
      return reject(404);
    if (
      !(
        await db.query(
          "SELECT FROM public.organization WHERE id=$1 " +
            (write ? "FOR UPDATE" : "FOR SHARE"),
          [org],
        )
      ).rowCount
    )
      return reject(404);
    const operator = !!(
      await db.query(
        "SELECT FROM public.pga_export_windows WHERE organization=$1",
        [org],
      )
    ).rowCount;
    const recent = async () =>
      (
        await db.query(
          `SELECT revision,paused,at,actor=$2 AS mine FROM public.pga_owner_pauses WHERE organization=$1 ORDER BY revision DESC LIMIT 10`,
          [org, user],
        )
      ).rows;
    let changes = await recent();
    if (write) {
      const current = changes[0];
      const paused = mode === "pause";
      if (
        stack ||
        operator ||
        revision !== String(current?.revision ?? 0) ||
        paused === (current?.paused ?? false)
      )
        return reject(409);
      await db.query(
        "INSERT INTO public.pga_owner_pauses(organization,revision,actor,paused) VALUES ($1,$2,$3,$4)",
        [org, Number(revision) + 1, user, paused],
      );
      changes = await recent();
    }
    await db.query("COMMIT");
    committed = true;
    return Response.json({ operator, stack, changes } satisfies PauseState, {
      headers,
    });
  } finally {
    try {
      if (!committed) await db.query("ROLLBACK");
    } finally {
      db.release();
    }
  }
}
