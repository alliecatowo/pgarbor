// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { confirmPassword, uuid } from "./github.mjs";

const reject = (status) => new Response(null, { status });
export async function protection(request, env, auth, session) {
  if (request.method !== "POST") return reject(405);
  if (request.headers.get("content-type") !== "application/json")
    return reject(415);
  const data = await request.json().catch(() => null);
  const revision = Number(request.headers.get("x-revision"));
  if (
    !Number.isSafeInteger(revision) ||
    revision < 1 ||
    typeof data?.branch !== "string" ||
    !/^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,63}$/.test(data.branch) ||
    !(
      (data.action === "protect" && data.id === undefined) ||
      (data.action === "remove" && uuid(data.id))
    )
  )
    return reject(400);
  const owner = session.user.id;
  if (!(await env.LINKS.limit({ key: owner })).success) return reject(429);
  if (!(await confirmPassword(request, auth, data.password)))
    return reject(403);
  const guard =
    "EXISTS(SELECT 1 FROM workspace w JOIN session s ON s.userId=w.owner WHERE w.owner=? AND w.revision=? AND s.id=?)";
  const args = [owner, revision, session.session.id];
  const [changed, list] = await env.DB.batch([
    data.action === "protect"
      ? env.DB.prepare(
          `INSERT INTO branch_protection(owner,branch,id)
      SELECT ?,?,? WHERE ${guard} AND (SELECT count(*) FROM branch_protection WHERE owner=?)<32
      ON CONFLICT DO NOTHING RETURNING id`,
        ).bind(owner, data.branch, crypto.randomUUID(), ...args, owner)
      : env.DB.prepare(
          `DELETE FROM branch_protection WHERE owner=? AND branch=? AND id=? AND ${guard} RETURNING id`,
        ).bind(owner, data.branch, data.id, ...args),
    env.DB.prepare(
      "SELECT branch,id FROM branch_protection WHERE owner=? ORDER BY branch",
    ).bind(owner),
  ]);
  if (!changed.results.length) return reject(409);
  return Response.json(
    { protections: list.results },
    { headers: { "cache-control": "private, no-store" } },
  );
}
