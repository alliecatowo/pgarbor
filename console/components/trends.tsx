// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import useSWR from "swr";
import { ChevronRight, RefreshCw } from "lucide-react";
import { Button } from "./ui/button";
import type { Metrics, Trends } from "@/lib/trends";
import type { Project } from "./projects";

const labels = {
  builds: "Build outcomes",
  p95: "Worker p95",
  exports: "Exports",
  reviews: "Review events",
};
type Metric = keyof typeof labels;
const value = (m: Metrics, key: Metric) =>
  key === "builds" ? m.ready + m.failed : m[key];
function display(m: Metrics, key: Metric) {
  if (key === "builds") return m.ready + " / " + m.failed;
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
  const scale = Math.max(
    1,
    ...(data?.days ?? []).map((m) => value(m, metric) ?? 0),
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
          <div className="grid grid-cols-2 gap-2 sm:grid-cols-4">
            {(Object.keys(labels) as Metric[]).map((key) => (
              <button
                key={key}
                onClick={() => setMetric(key)}
                aria-pressed={metric === key}
                className="border rounded-lg px-2 py-2 text-left text-xs hover:bg-muted aria-pressed:border-emerald-700 aria-pressed:bg-emerald-50 aria-pressed:text-emerald-900"
              >
                {labels[key]}
                <strong className="block mt-1 text-base tabular-nums">
                  {display(data.total, key)}
                </strong>
              </button>
            ))}
          </div>
          <p className="my-3 text-xs text-muted-foreground" aria-live="polite">
            {description(data.total, metric)}
          </p>
          <ol
            aria-label="Daily totals"
            className="max-h-[40dvh] overflow-y-auto"
            key={url + metric}
          >
            {data.days.map((d, i) => {
              const n = value(d, metric);
              const title =
                d.day +
                " · " +
                (metric === "builds"
                  ? d.ready + " ready, " + d.failed + " failed"
                  : labels[metric] + " " + display(d, metric));
              return (
                <li key={d.day}>
                  <button
                    className="group flex w-full gap-2 items-center rounded-md px-1 py-2.5 hover:bg-muted focus-visible:outline-offset-[-2px] text-xs tabular-nums"
                    aria-label={title}
                    onClick={() =>
                      inspect({
                        project,
                        day: d.day,
                        category: metric === "p95" ? "builds" : metric,
                      })
                    }
                  >
                    <time dateTime={d.day} className="w-12 text-left shrink-0">
                      {i === 0 ? "Today" : d.day.slice(5)}
                    </time>
                    <span className="relative flex h-3 flex-1 overflow-hidden rounded bg-muted group-hover:bg-background">
                      {metric === "builds" ? (
                        <>
                          <span
                            className="bg-emerald-600"
                            style={{ width: (100 * d.ready) / scale + "%" }}
                          />
                          <span
                            className="bg-red-500"
                            style={{ width: (100 * d.failed) / scale + "%" }}
                          />
                        </>
                      ) : (
                        <span
                          className="bg-emerald-600"
                          style={{ width: (100 * (n ?? 0)) / scale + "%" }}
                        />
                      )}
                    </span>
                    <span className="min-w-14 text-right">
                      {display(d, metric)}
                    </span>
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
