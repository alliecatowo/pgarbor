// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import useSWR from "swr";
import { ChevronRight, RefreshCw } from "lucide-react";
import { Button } from "./ui/button";
import { outcomeLabels, type Outcome } from "@/lib/sql-outcomes";
import type { Metrics, Trends } from "@/lib/trends";
import type { Project } from "./projects";

const labels = {
  builds: "Build outcomes",
  p95: "Worker p95",
  outcomes: "SQL outcomes",
  sqlP95: "SQL p95",
  exports: "Exports",
  reviews: "Review events",
};
type Metric = keyof typeof labels;
function segments(
  m: Metrics,
  key: Metric,
  outcome: Outcome,
): [string, number][] {
  const ok = "bg-emerald-600",
    error = "bg-red-500",
    disconnected = "bg-sky-500";
  if (key === "builds")
    return [
      [ok, m.ready],
      [error, m.failed],
    ];
  if (key === "outcomes") {
    if (outcome === "outcomes")
      return [
        [ok, m.successes],
        [error, m.sqlFailures],
        [disconnected, m.disconnects],
      ];
    const color =
      outcome === "successes"
        ? ok
        : outcome === "disconnects"
          ? disconnected
          : error;
    return [[color, m[outcome]]];
  }
  return [[ok, Number(m[key] ?? 0)]];
}

function eventCategory(metric: Metric, outcome: Outcome) {
  if (metric === "p95") return "builds";
  if (metric === "sqlP95") return "timed";
  return metric === "outcomes" ? outcome : metric;
}

function dayLabel(d: Metrics, metric: Metric, outcome: Outcome) {
  if (metric === "builds") return d.ready + " ready, " + d.failed + " failed";
  if (metric !== "outcomes") return labels[metric] + " " + display(d, metric);
  if (outcome === "outcomes")
    return (
      d.successes +
      " succeeded, " +
      d.sqlFailures +
      " failed, " +
      d.disconnects +
      " disconnected"
    );
  return outcomeLabels[outcome] + " " + d[outcome];
}

function display(m: Metrics, key: Metric) {
  if (key === "builds") return m.ready + " / " + m.failed;
  if (key === "sqlP95")
    return m.sqlP95 === null
      ? "No data"
      : BigInt(m.sqlP95).toLocaleString("en-US") + " ms";
  if (key === "p95")
    return m.p95 === null ? "No data" : m.p95.toLocaleString() + " ms";
  return m[key].toLocaleString();
}
function description(total: Metrics, key: Metric) {
  switch (key) {
    case "builds":
      return "Ready / failed · Each retry has its own outcome.";
    case "p95":
      return (
        "95th percentile across " +
        total.attempts +
        (total.attempts === 1
          ? " measured attempt ("
          : " measured attempts (") +
        total.errors +
        " failed). Excludes queue time."
      );
    case "sqlP95":
      return (
        "95th percentile across " +
        total.timed +
        (total.timed === 1 ? " timed SQL success." : " timed SQL successes.") +
        " Excludes failures and disconnects."
      );
    case "exports":
      return "Prepared files, including GitHub runs and review opens. Delivery is unconfirmed.";
    case "reviews":
      return "Review links created, retired, expired or marked out of date.";
  }
}
export default function TeamTrends({
  team,
  user,
  org,
  projects,
  inspect,
}: {
  team: string;
  user: string;
  org: string;
  projects: Project[];
  inspect: (filters: {
    project: string;
    day: string;
    category: string;
  }) => void;
}) {
  const [period, setPeriod] = useState("7");
  const [outcome, setOutcome] = useState<Outcome>("outcomes");
  const [project, setProject] = useState("");
  const [metric, setMetric] = useState<Metric>("builds");
  const params = new URLSearchParams({ days: period });
  if (project) params.set("project", project);
  const url = "/api/teams/" + encodeURIComponent(team) + "/activity?" + params;
  const { data, error, mutate, isValidating } = useSWR<Trends>(
    [url, org, user],
    async () => {
      const res = await fetch(url, { cache: "no-store" });
      if (!res.ok) throw Error("Trends unavailable");
      return res.json();
    },
    { refreshInterval: 30000, shouldRetryOnError: false },
  );
  const days = (data?.days ?? []).map((d) => ({
    ...d,
    bars: segments(d, metric, outcome),
  }));
  const scale = Math.max(
    1,
    ...days.map((d) => d.bars.reduce((sum, [, n]) => sum + n, 0)),
  );
  return (
    <section aria-label="Team trends" className="min-w-0">
      <div className="flex items-center gap-2 mb-3">
        <select
          aria-label="Trend project"
          className="min-w-0 flex-1 text-sm border rounded-lg p-1.5"
          value={project}
          onChange={(e) => setProject(e.target.value)}
        >
          <option value="">All projects</option>
          {projects.map((p) => (
            <option key={p.id} value={p.id}>
              {p.name}
            </option>
          ))}
        </select>
        <select
          aria-label="Trend period"
          className="text-sm border rounded-lg p-1.5"
          value={period}
          onChange={(e) => setPeriod(e.target.value)}
        >
          {["7", "14", "30"].map((n) => (
            <option key={n} value={n}>
              {n} days
            </option>
          ))}
        </select>
        <Button
          size="icon-sm"
          variant="ghost"
          aria-label="Refresh trends"
          onClick={() => mutate()}
        >
          <RefreshCw className={isValidating ? "animate-spin" : ""} />
        </Button>
      </div>
      {error ? (
        <p role="alert">Check team access and refresh trends.</p>
      ) : !data ? (
        <p role="status">Loading trends…</p>
      ) : (
        <>
          <div className="grid grid-cols-2 gap-2 sm:grid-cols-3">
            {(Object.keys(labels) as Metric[]).map((key) => (
              <button
                key={key}
                onClick={() => setMetric(key)}
                aria-pressed={metric === key}
                className="min-w-0 break-words border rounded-lg px-2 py-2 text-left text-xs hover:bg-muted aria-pressed:border-emerald-700 aria-pressed:bg-emerald-50 aria-pressed:text-emerald-900"
              >
                {labels[key]}
                <strong className="block mt-1 text-base tabular-nums">
                  {display(data.total, key)}
                </strong>
              </button>
            ))}
          </div>
          {metric === "outcomes" ? (
            <div
              aria-live="polite"
              className="my-3 flex flex-wrap gap-x-3 gap-y-1 text-xs text-muted-foreground"
            >
              <span>
                <span className="inline-block size-2 rounded-full bg-emerald-600" />{" "}
                {data.total.successes} succeeded
              </span>
              <span>
                <span className="inline-block size-2 rounded-full bg-red-500" />{" "}
                {data.total.sqlFailures} failed
              </span>
              <span>
                <span className="inline-block size-2 rounded-full bg-sky-500" />{" "}
                {data.total.disconnects} disconnected
              </span>
            </div>
          ) : (
            <p
              className="my-3 text-xs text-muted-foreground"
              aria-live="polite"
            >
              {description(data.total, metric)}
            </p>
          )}
          {metric === "outcomes" && (
            <label className="mb-3 flex flex-wrap items-center gap-2 text-xs">
              Finished in UTC
              <select
                aria-label="SQL outcome"
                value={outcome}
                onChange={(e) => setOutcome(e.target.value as Outcome)}
                className="min-w-0 flex-1 rounded-lg border p-1.5"
              >
                {Object.entries(outcomeLabels).map(([key, label]) => (
                  <option key={key} value={key}>
                    {label} ({data.total[key as Outcome]})
                  </option>
                ))}
              </select>
            </label>
          )}
          <ol
            aria-label="Daily totals"
            className="max-h-[40dvh] overflow-y-auto"
            key={url + metric + outcome}
          >
            {days.map((d, i) => {
              const reading =
                metric === "outcomes"
                  ? d[outcome].toLocaleString()
                  : display(d, metric);
              const title = d.day + " · " + dayLabel(d, metric, outcome);
              return (
                <li key={d.day}>
                  <button
                    className="group flex w-full gap-2 items-center rounded-md px-1 py-2.5 hover:bg-muted focus-visible:outline-offset-[-2px] text-xs tabular-nums"
                    aria-label={title}
                    onClick={() =>
                      inspect({
                        project,
                        day: d.day,
                        category: eventCategory(metric, outcome),
                      })
                    }
                  >
                    <time dateTime={d.day} className="w-12 text-left shrink-0">
                      {i === 0 ? "Today" : d.day.slice(5)}
                    </time>
                    <span className="relative flex h-3 flex-1 overflow-hidden rounded bg-muted group-hover:bg-background">
                      {d.bars.map(([color, n]) => (
                        <span
                          key={color}
                          className={color}
                          style={{ width: (100 * n) / scale + "%" }}
                        />
                      ))}
                    </span>
                    <span className="min-w-14 text-right">{reading}</span>
                    <ChevronRight size={13} />
                  </button>
                </li>
              );
            })}
          </ol>
        </>
      )}
    </section>
  );
}
