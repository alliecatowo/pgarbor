// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import {
  metrics,
  periods,
  type Metric,
  type Period,
  type trends,
} from "@/lib/activity-trends";
const timeLabel = (seconds: number, period: Period) => {
  const iso = new Date(seconds * 1000).toISOString();
  return period === "week"
    ? iso.slice(0, 10)
    : iso.slice(5, 16).replace("T", " ");
};
export function ActivityChart({
  chart,
  metric,
  period,
  selected,
  choose,
  changePeriod,
  changeMetric,
}: {
  chart: ReturnType<typeof trends>;
  metric: Metric;
  period: Period;
  selected?: number;
  choose: (time?: number) => void;
  changeMetric: (metric: Metric) => void;
  changePeriod: (period: Period) => void;
}) {
  const [hover, inspect] = useState<number>();
  const { buckets, peak, start, end } = chart;
  const scale = metric === "rate" ? 100 : Math.max(1, peak?.value ?? 0);
  const format = (n: number | null) =>
    n === null
      ? "—"
      : metric === "rate"
        ? Number(n.toFixed(1)) + "%"
        : metric === "requests"
          ? String(n)
          : n + " ms";
  const detail = (b: (typeof buckets)[number]) => {
    const sample =
      metric === "rate"
        ? b.failed + " errors / " + b.completed + " completed"
        : metric === "cpu"
          ? b.measured + " measured"
          : metric === "p95"
            ? b.timed + " timed"
            : b.failed + " errors";
    return (
      timeLabel(b.time, period) +
      " UTC · " +
      format(b.value) +
      " " +
      metrics[metric] +
      " · " +
      sample
    );
  };
  const focus = buckets.find((b) => b.time === (hover ?? selected)) ?? peak;
  const fill = {
    requests: "bg-emerald-700",
    rate: "bg-rose-600",
    cpu: "bg-indigo-600",
    p95: "bg-sky-700",
  };
  return (
    <section
      aria-label="Activity trends"
      className="min-w-0 rounded-xl border p-3"
    >
      <div className="grid grid-cols-2 gap-2 text-xs">
        <label className="grid min-w-0 gap-1">
          Chart metric
          <select
            className="h-8 min-w-0 rounded-lg border px-1"
            value={metric}
            onChange={(e) => changeMetric(e.target.value as Metric)}
          >
            {Object.entries(metrics).map(([key, label]) => (
              <option key={key} value={key}>
                {label}
              </option>
            ))}
          </select>
        </label>
        <label className="grid min-w-0 gap-1">
          UTC intervals
          <select
            className="h-8 min-w-0 rounded-lg border px-1"
            value={period}
            onChange={(e) => changePeriod(e.target.value as Period)}
          >
            {Object.entries(periods).map(([key, p]) => (
              <option key={key} value={key}>
                {p.label}
              </option>
            ))}
          </select>
        </label>
      </div>
      <div className="mt-3 flex flex-wrap items-center justify-between gap-1 text-xs">
        <span className="text-muted-foreground">Scale 0 – {format(scale)}</span>
        {peak && (
          <button
            type="button"
            className="cursor-pointer font-semibold text-emerald-800 underline underline-offset-4"
            onClick={() => choose(peak.time)}
          >
            Inspect peak · {format(peak.value)}
          </button>
        )}
      </div>
      <div
        className="mt-2 flex h-24 gap-0.5"
        role="group"
        aria-label={metrics[metric] + " by UTC interval"}
        onMouseLeave={() => inspect(undefined)}
      >
        {buckets.map((b) => (
          <button
            key={b.time}
            type="button"
            aria-label={detail(b)}
            title={detail(b)}
            aria-pressed={selected === b.time}
            onFocus={() => inspect(b.time)}
            onBlur={() => inspect(undefined)}
            onMouseEnter={() => inspect(b.time)}
            onClick={() => choose(selected === b.time ? undefined : b.time)}
            className="relative min-w-0 flex-1 cursor-pointer rounded bg-muted hover:bg-emerald-100 aria-pressed:ring-2 aria-pressed:ring-emerald-800"
          >
            {b.value !== null && b.requests > 0 && (
              <span
                className={
                  "absolute inset-x-0 bottom-0 rounded " + fill[metric]
                }
                style={{
                  height:
                    b.value === 0
                      ? "2px"
                      : "max(3px, " + (b.value * 100) / scale + "%)",
                }}
              />
            )}
            {metric === "requests" && b.failed > 0 && (
              <span
                className="absolute inset-x-0 bottom-0 rounded bg-rose-600"
                style={{
                  height: "max(3px, " + (b.failed * 100) / scale + "%)",
                }}
              />
            )}
          </button>
        ))}
      </div>
      <div className="mt-1 flex justify-between text-[11px] text-muted-foreground">
        <span>{timeLabel(start, period)}</span>
        <span>{timeLabel(end, period)}</span>
      </div>
      <p className="mt-2 text-xs tabular-nums" aria-live="polite">
        {focus ? detail(focus) : "No measurements in these intervals."}
      </p>
      <p className="mt-1 text-xs text-muted-foreground">
        Latest interval is partial.{" "}
        {metric === "requests"
          ? "Red marks errors."
          : metric === "rate"
            ? "Pending requests are excluded."
            : "Blank intervals have no measurements."}
      </p>
    </section>
  );
}
