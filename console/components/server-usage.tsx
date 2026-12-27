// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";

import { useState } from "react";
import type { SqlDay, Statement } from "@/lib/usage";
import { Badge } from "./ui/badge";

export function sumRuns(days: SqlDay[]) {
  const total = {
    runs: 0,
    failed: 0,
    disconnected: 0,
    disconnectedMs: BigInt(0),
    missing: 0,
    elapsedMs: BigInt(0),
    failedMs: BigInt(0),
  };
  for (const d of days) {
    total.runs += d.runs;
    total.failed += d.failed;
    total.disconnected += d.disconnected ?? 0;
    total.disconnectedMs += BigInt(d.disconnectedMs ?? "0");
    total.missing += d.missing;
    total.elapsedMs += BigInt(d.elapsedMs);
    total.failedMs += BigInt(d.failedMs);
  }
  return total;
}

const ms = (n: bigint) => n.toLocaleString("en-US") + " ms";
const count = (n: number) =>
  n.toLocaleString("en-US") + (n === 1 ? " run" : " runs");

export function ServerUsage({
  lines,
  total,
}: {
  lines: Statement["lines"];
  total: ReturnType<typeof sumRuns>;
}) {
  const [day, setDay] = useState("");
  const dates = [...new Set(lines.flatMap((l) => l.sqlDays.map((d) => d.day)))]
    .sort()
    .reverse();
  const selected = dates.includes(day) ? day : "";
  const projects = lines
    .map((l) => ({
      ...l,
      ...sumRuns(l.sqlDays.filter((d) => !selected || selected === d.day)),
    }))
    .filter((p) => p.runs)
    .sort((a, b) => b.runs - a.runs);
  const scope = selected
    ? sumRuns(lines.flatMap((l) => l.sqlDays.filter((d) => d.day === selected)))
    : total;
  return (
    <section
      aria-label="Server SQL usage"
      className="mt-5 rounded-xl border p-4 text-sm"
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h3 className="font-semibold">Server SQL</h3>
        <select
          aria-label="SQL activity day"
          className="rounded-md border px-2 py-1 text-xs"
          value={selected}
          onChange={(e) => setDay(e.target.value)}
        >
          <option value="">All days</option>
          {dates.map((date) => (
            <option key={date} value={date}>
              {date} UTC
            </option>
          ))}
        </select>
      </div>
      <div
        className="my-3 flex flex-wrap items-baseline gap-x-4 gap-y-1 tabular-nums"
        aria-live="polite"
      >
        <strong className="text-xl">{count(scope.runs)}</strong>
        <span>
          {scope.runs - scope.failed - scope.missing - scope.disconnected}{" "}
          succeeded
        </span>
        <span>{scope.failed} failed</span>
        {scope.disconnected > 0 && (
          <span>{scope.disconnected} disconnected</span>
        )}
        {scope.missing > 0 && (
          <Badge variant="secondary">{scope.missing} unmeasured</Badge>
        )}
      </div>
      <p className="text-xs text-muted-foreground">
        {scope.missing === scope.runs
          ? "Elapsed time unavailable"
          : ms(scope.elapsedMs) +
            " measured · " +
            ms(scope.failedMs) +
            " on failed runs"}
        {scope.disconnected > 0 &&
          " · " + ms(scope.disconnectedMs) + " before disconnect"}
      </p>
      <ul className="mt-4 space-y-4">
        {projects.map((p) => (
          <li key={p.project}>
            <div className="flex flex-wrap justify-between gap-x-4 gap-y-1 text-xs">
              <span className="break-all font-medium">
                {p.team} / {p.name}
              </span>
              <span className="tabular-nums">
                {[
                  count(p.runs),
                  p.failed + " failed",
                  p.disconnected && p.disconnected + " disconnected",
                  p.missing && p.missing + " unmeasured",
                  p.missing < p.runs && ms(p.elapsedMs),
                ]
                  .filter(Boolean)
                  .join(" · ")}
              </span>
            </div>
            <div
              aria-hidden="true"
              className="mt-1.5 flex h-2 overflow-hidden rounded-full bg-muted"
            >
              {[
                [
                  p.runs - p.failed - p.missing - p.disconnected,
                  "bg-emerald-600",
                ],
                [p.disconnected, "bg-sky-500"],
                [p.failed, "bg-rose-600"],
                [p.missing, "bg-amber-500"],
              ].map(([n, color]) => (
                <span
                  key={color}
                  className={String(color)}
                  style={{ width: (Number(n) / scope.runs) * 100 + "%" }}
                />
              ))}
            </div>
          </li>
        ))}
      </ul>
      <p className="mt-4 text-xs text-muted-foreground">
        Each bar shows a project’s share of runs. Green marks success, red marks
        failure, blue marks client disconnects and amber marks missing outcomes.
        Days use the UTC start time.
      </p>
      {total.missing > 0 && (
        <p className="mt-2 text-xs font-medium text-amber-800">
          Some runs in this period have no recorded outcome. Refresh after they
          finish. If timings stay missing, contact your operator.
        </p>
      )}
    </section>
  );
}
