// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import type { Usage } from "../components/cloud-usage";

export function usageScenario(data: Usage, growth: number) {
  const days = Array.from({ length: 30 }, (_, i) =>
    new Date(Date.parse(data.today) - (30 - i) * 86400000)
      .toISOString()
      .slice(0, 10),
  ).filter((day) => day > data.since);
  const totals = new Map(days.map((day) => [day, 0]));
  let requests = 0,
    timed = 0,
    wall = 0;
  for (const row of data.requests) {
    if (!totals.has(row.day)) continue;
    totals.set(row.day, totals.get(row.day)! + row.requests);
    requests += row.requests;
    if (row.wall_ms !== null) {
      timed += row.timed;
      wall += row.wall_ms;
    }
  }
  const trafficDays = days.filter(
    (day) => data.transfer_start && day > data.transfer_start,
  );
  const outbound = (data.transfers ?? []).reduce(
    (sum, t) => sum + (trafficDays.includes(t.day) ? t.bytes : 0),
    0,
  );
  const peak = Math.max(0, ...totals.values());
  const storage = Math.max(
    data.storage?.total_bytes ?? 0,
    ...data.samples.map((r) => r.peak_bytes),
  );
  // Keep small nonzero measurements visible in the editable inputs.
  const estimate = (value: number) => String(Math.ceil(value * 1e6) / 1e6);
  const monthly = (units: number, count: number, divisor: number) =>
    count ? estimate((units * 30 * growth) / (count * divisor)) : "";
  return {
    days: days.length,
    requests,
    timed,
    peak: peak * growth,
    projected: days.length
      ? Math.ceil((requests * 30 * growth) / days.length)
      : null,
    capped: [...totals.values()].filter((n) => n >= data.daily_limit).length,
    over: [...totals.values()].filter((n) => n * growth > data.daily_limit)
      .length,
    trafficDays: trafficDays.length,
    inputs: {
      members: "1",
      projects: data.storage ? "1" : "0",
      previews: String(data.storage?.active_previews ?? 0),
      compute_hours:
        timed === requests ? monthly(wall, days.length, 3600000) : "",
      storage_gb: storage ? estimate(storage / 1e9) : "",
      egress_gb: data.transfers
        ? monthly(outbound, trafficDays.length, 1e9)
        : "",
    },
  };
}
