// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export type Measurement = {
  started: number;
  elapsed: number | null;
  cpuMs?: number | null;
  outcome: "ok" | "failed" | "conflict" | "unavailable" | "pending";
};
export const metrics = {
  requests: "Requests",
  rate: "Error rate",
  p95: "Compute p95",
  cpu: "Total CPU",
};
export type Metric = keyof typeof metrics;
export const periods = {
  hour: { step: 300, count: 12, label: "12 × 5 minutes" },
  day: { step: 3600, count: 24, label: "24 hours" },
  week: { step: 86400, count: 7, label: "7 days" },
};
export type Period = keyof typeof periods;
export const issue = (event: Measurement) =>
  event.outcome !== "ok" && event.outcome !== "pending";
export function summarize(items: Measurement[]) {
  const completed = items.filter((e) => e.outcome !== "pending").length;
  const failed = items.filter(issue).length;
  const times = items
    .flatMap((e) => (e.elapsed == null ? [] : [e.elapsed]))
    .sort((a, b) => a - b);
  const cpu = items.flatMap((e) => (e.cpuMs == null ? [] : [e.cpuMs]));
  return {
    requests: items.length,
    completed,
    failed,
    rate: completed ? (100 * failed) / completed : null,
    timed: times.length,
    p95: times[Math.ceil(times.length * 0.95) - 1] ?? null,
    measured: cpu.length,
    cpu: cpu.length ? cpu.reduce((a, b) => a + b, 0) : null,
  };
}
// A short display prefix is not unique. Keep the full grant ID for selection
// and group historical events even after their credential has been revoked.
export function connectionActivity(
  events: (Measurement & {
    source: string;
    client?: string;
    preview?: string;
    repository?: string;
  })[],
) {
  const groups = new Map<string, { target: string; items: Measurement[] }>();
  for (const event of events) {
    if (event.source !== "api" || !event.client) continue;
    const group = groups.get(event.client) ?? {
      target: event.preview
        ? ["Preview", event.repository, event.preview]
            .filter(Boolean)
            .join(" · ")
        : "Project",
      items: [] as Measurement[],
    };
    group.items.push(event);
    groups.set(event.client, group);
  }
  return Array.from(groups, ([id, { target, items }]) => ({
    id,
    target,
    ...summarize(items),
  })).sort(
    (a, b) =>
      b.failed - a.failed ||
      b.requests - a.requests ||
      a.id.localeCompare(b.id),
  );
}

export function trends(
  events: Measurement[],
  now: number,
  period: Period,
  metric: Metric,
) {
  const { step, count } = periods[period];
  const end = Math.floor(now / step) * step;
  const start = end - (count - 1) * step;
  const groups = Array.from({ length: count }, () => [] as Measurement[]);
  for (const e of events)
    groups[Math.floor((e.started - start) / step)]?.push(e);
  const buckets = groups.map((items, i) => {
    const stats = summarize(items);
    return { ...stats, time: start + i * step, value: stats[metric] };
  });
  // Prefer the most recent interval on ties. Empty buckets have no peak.
  const peak = buckets
    .filter((b) => b.requests && b.value !== null)
    .sort((a, b) => (b.value ?? 0) - (a.value ?? 0) || b.time - a.time)[0];
  return { buckets, peak, start, end, step };
}

// Explicit allowlist. Never inherit new workspace or identity fields from the log.
export function incidentReport(
  now: number,
  items: (Measurement & {
    requestId?: string | null;
    operation: string;
    source: string;
    editor?: string;
    reviewer?: string;
  })[],
) {
  return {
    format: "pgarbor-incident-v1",
    observedAt: new Date(now * 1000).toISOString(),
    events: items.map((e) => ({
      requestId: e.requestId ?? null,
      startedAt: new Date(e.started * 1000).toISOString(),
      source: e.editor || e.reviewer ? "team" : e.source,
      operation: e.operation,
      outcome: e.outcome,
      elapsedMs: e.elapsed,
      cpuMs: e.cpuMs ?? null,
    })),
  };
}

export const conditions = {
  failed: "Failed requests",
  conflict: "Write conflicts",
  interrupted: "Interrupted requests",
  slow: "Slow compute",
};
export type Condition = keyof typeof conditions;
export function inCondition(
  event: Measurement,
  now: number,
  condition: Condition,
) {
  if (event.started <= now - 900 || event.started > now) return false;
  if (condition === "slow")
    return event.elapsed != null && event.elapsed > 2000;
  if (condition === "interrupted")
    return (
      event.outcome === "unavailable" ||
      (event.outcome === "pending" && now - event.started > 60)
    );
  return event.outcome === condition;
}
export function healthSignals(events: Measurement[], now: number) {
  const stats = summarize(
    events.filter((e) => e.started > now - 900 && e.started <= now),
  );
  return (Object.keys(conditions) as Condition[]).flatMap((condition) => {
    const count = events.filter((e) => inCondition(e, now, condition)).length;
    const active =
      condition === "slow"
        ? stats.timed >= 5 && (stats.p95 ?? 0) > 2000
        : count >= { failed: 5, conflict: 3, interrupted: 1 }[condition];
    if (!active) return [];
    const message = {
      failed: count + " failed requests. Inspect the outcomes before retrying.",
      conflict: count + " conflicts. Check for concurrent writers.",
      interrupted:
        count + " interrupted or unconfirmed. Verify saves before retrying.",
      slow:
        "Compute p95 " +
        stats.p95 +
        " ms across " +
        stats.timed +
        " timed requests.",
    }[condition];
    return [{ condition, message }];
  });
}

export type RunContext = {
  requestId?: string | null;
  repository?: string;
  github?: { run: string; attempt: string; revision: number };
};

export function matchesRequest(event: RunContext, search: string) {
  const text = search.trim().toLowerCase();
  if (!text || event.requestId?.startsWith(text)) return true;
  if (!event.github || !event.repository) return false;
  const { run, attempt } = event.github;
  if (text === "run:" + run) return true;
  const base =
    "https://github.com/" +
    event.repository.toLowerCase() +
    "/actions/runs/" +
    run;
  const path = text.split(/[?#]/, 1)[0].replace(/\/$/, "");
  return path === base || path === base + "/attempts/" + attempt;
}
