// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
const week = 7 * 86400;
async function check(operation) {
  try {
    return (await operation()) === true ? 1 : 0;
  } catch {
    return 0;
  }
}
// Only a scheduled invocation can initiate checks. Never forward credentials.
export async function sampleServices(env, request = fetch) {
  const now = Math.floor(Date.now() / 1000);
  const get = async (path) => {
    const result = await request(env.ORIGIN + path, {
      redirect: "manual",
      cache: "no-store",
      signal: AbortSignal.timeout(8000),
    });
    if (result.status !== 200) throw Error("Probe failed");
    return result;
  };
  const outcomes = await Promise.all([
    check(async () =>
      (await (await get("/console")).text()).includes(
        "<title>Console · PGArbor</title>",
      ),
    ),
    check(
      async () =>
        typeof (await (await get("/api/free/providers")).json()).github ===
        "boolean",
    ),
    check(() => env.COMPUTE.probe()),
  ]);
  await env.DB.batch([
    env.DB.prepare("INSERT OR IGNORE INTO service_check VALUES(?,?,?,?)").bind(
      now,
      ...outcomes,
    ),
    env.DB.prepare("DELETE FROM service_check WHERE checked < ?").bind(
      now - week,
    ),
    // Publish the bounded history in the same transaction. Public reads cost one row.
    env.DB.prepare(
      `INSERT OR REPLACE INTO service_report (id, samples)
      SELECT ?,json_group_array(json_object('checked',checked,'console',console,'gateway',gateway,'compute',compute))
      FROM (SELECT checked,console,gateway,compute FROM service_check ORDER BY checked DESC LIMIT 1100)`,
    ).bind(1),
  ]);
}
export async function serviceStatus(db) {
  const now = Math.floor(Date.now() / 1000);
  const row = await db
    .prepare("SELECT samples FROM service_report WHERE id=?")
    .bind(1)
    .first();
  const samples = row
    ? JSON.parse(row.samples).filter(
        (s) => s.checked >= now - week && s.checked <= now,
      )
    : [];
  return Response.json(
    { now, samples },
    { headers: { "Cache-Control": "no-store" } },
  );
}
