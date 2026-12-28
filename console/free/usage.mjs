// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export const totalImages =
  "current_bytes+history_bytes+checkpoint_bytes+preview_bytes+staged_bytes";

// Retry on the next sweep if the hourly run was missed. Never fill gaps with
// zeroes or retroactively count a new file for an earlier hour.
export function sampleUsage(db) {
  return db.batch([
    db
      .prepare(
        `INSERT INTO image_sample(owner,hour,bytes)
     SELECT owner,unixepoch()/3600,${totalImages} FROM image_usage i
     WHERE NOT EXISTS(SELECT 1 FROM image_sample s WHERE s.owner=i.owner AND s.hour=unixepoch()/3600)
     ON CONFLICT DO NOTHING`,
      )
      .bind(),
    db
      .prepare(
        "DELETE FROM request_meter WHERE id IN (SELECT id FROM request_meter WHERE day<date('now','-30 days') LIMIT 500)",
      )
      .bind(),
    db
      .prepare(
        "DELETE FROM image_sample WHERE hour<unixepoch(date('now','-30 days'))/3600",
      )
      .bind(),
  ]);
}

export async function usage(db, owner) {
  const [account, storage, requests, samples] = await db.batch([
    db
      .prepare(
        `SELECT date('now') today,unixepoch() now,(SELECT day FROM meter_start WHERE owner=?) since,(SELECT report_id FROM meter_start WHERE owner=?) report_id,coalesce((SELECT used FROM query_budget WHERE owner=? AND day=date('now')),0) used`,
      )
      .bind(owner, owner, owner),
    db
      .prepare(
        `SELECT current_bytes,history_bytes,checkpoint_bytes,preview_bytes,staged_bytes,${totalImages} total_bytes,
   (SELECT count(*) FROM live_preview WHERE owner=i.owner) active_previews FROM image_usage i WHERE i.owner=?`,
      )
      .bind(owner),
    db
      .prepare(
        `SELECT day,scope,sum(units) requests,count(t.admission) timed,sum(t.cpu_ms) cpu_ms,sum(t.wall_ms) wall_ms
         FROM request_meter m LEFT JOIN sql_timing t ON t.admission=m.id WHERE owner=? AND day BETWEEN date('now','-30 days') AND date('now') GROUP BY day,scope ORDER BY day,scope`,
      )
      .bind(owner),
    db
      .prepare(
        `SELECT date(hour*3600,'unixepoch') day,count(*) samples,round(avg(bytes)) mean_bytes,max(bytes) peak_bytes FROM image_sample WHERE owner=? AND hour BETWEEN unixepoch(date('now','-30 days'))/3600 AND unixepoch()/3600 GROUP BY day ORDER BY day`,
      )
      .bind(owner),
  ]);
  const info = account.results[0];
  const recorded = requests.results
    .filter((r) => r.day === info.today)
    .reduce((sum, r) => sum + r.requests, 0);
  return Response.json(
    {
      format: "pgarbor-usage-v1",
      plan: "Free",
      ...info,
      daily_limit: 120,
      recorded_today: recorded,
      storage: storage.results[0] ?? null,
      requests: requests.results,
      samples: samples.results,
    },
    { headers: { "cache-control": "private, no-store" } },
  );
}
