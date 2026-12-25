// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { outcomeLabels } from "@/lib/sql-outcomes";
import TeamTrends from "./trends";
import { useState } from "react";
import useSWR, { SWRConfig } from "swr";
import {
  Activity,
  ChartNoAxesColumn,
  ArrowDownToLine,
  CheckCircle2,
  CircleAlert,
  Clock3,
  GitPullRequest,
  RefreshCw,
} from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
  DialogTrigger,
} from "./ui/dialog";
import type { ActivityEvent, HistoryPage } from "@/lib/activity";
import type { Project } from "./projects";

const titles: Record<string, string> = {
  "query-started": "Server SQL requested",
  "query-finished": "Server SQL finished",
  "query-disconnected": "SQL client disconnected",
  "query-failed": "Server SQL failed",
  queued: "Build queued",
  retry: "Retry queued",
  ready: "Snapshot ready",
  failed: "Build failed",
  "attempt-error": "Worker attempt failed",
  "attempt-built": "Worker finished building",
  export: "Export prepared",
  "fixture-paused": "CI downloads paused",
  "fixture-resumed": "CI downloads resumed",
  "review-created": "Review created",
  "review-retired": "Review retired",
  "review-expired": "Review expired",
  "review-stale": "Review out of date",
};
function savePage(events: ActivityEvent[]) {
  const file = new Blob(
    events.map((event) => JSON.stringify(event) + "\n"),
    { type: "application/x-ndjson" },
  );
  const link = document.createElement("a");
  link.href = URL.createObjectURL(file);
  link.download = "pgarbor-activity-" + events[0].id + ".jsonl";
  link.click();
  setTimeout(() => URL.revokeObjectURL(link.href), 5000);
}
const explanations = {
  statement: "Statement error · Check SQL and engine support.",
  busy: "Runner busy · Wait before retrying.",
  stopped: "Run stopped · Check time and output limits with the operator.",
  unavailable:
    "Runner unavailable · Ask the operator to check connectivity and responses.",
};
function Row({ event: e }: { event: ActivityEvent }) {
  const failed =
    e.action === "query-failed" ||
    e.action === "failed" ||
    e.action === "attempt-error";
  const Icon = failed
    ? CircleAlert
    : e.action === "ready"
      ? CheckCircle2
      : e.action === "export"
        ? ArrowDownToLine
        : e.action.startsWith("review-")
          ? GitPullRequest
          : Clock3;
  return (
    <li className="flex gap-3 border-t py-3 text-sm">
      <span
        className={
          "grid size-8 shrink-0 place-items-center rounded-full " +
          (failed
            ? "bg-red-50 text-red-700"
            : e.action === "ready"
              ? "bg-emerald-50 text-emerald-700"
              : "bg-muted text-muted-foreground")
        }
      >
        <Icon size={16} />
      </span>
      <div className="grow min-w-0">
        <div className="flex flex-wrap justify-between gap-x-3">
          <b>
            {Object.hasOwn(titles, e.action)
              ? titles[e.action]
              : "Project event"}
          </b>
          <time
            dateTime={e.at}
            className="font-mono text-xs text-muted-foreground"
          >
            {e.at.slice(0, 19).replace("T", " ")} UTC
          </time>
        </div>
        <div className="break-words">{e.name}</div>
        {e.failure && <p className="my-1 text-xs">{explanations[e.failure]}</p>}
        <div className="flex flex-wrap gap-x-3 text-xs text-muted-foreground tabular-nums">
          {e.generation > 0 && <span>Retry {e.generation}</span>}
          {e.ms !== null && <span>{e.ms.toLocaleString()} ms</span>}
          {e.bytes !== null && <span>{e.bytes.toLocaleString()} bytes</span>}
          {e.run && <span>GitHub run #{e.run}</span>}
          {e.reconstructed && <span>Reconstructed history</span>}
        </div>
      </div>
    </li>
  );
}
type Props = { team: string; org: string; user: string; projects: Project[] };
const empty = { project: "", category: "all", day: "", run: "" };
function Timeline({
  team,
  org,
  user,
  projects,
  initial = empty,
}: Props & { initial?: typeof empty }) {
  const [filters, setFilters] = useState(initial);
  const [pages, go] = useState<string[]>([]);
  const before = pages.at(-1);
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(filters))
    if (value) params.set(key, value);
  if (before) params.set("before", before);
  const url = "/api/teams/" + encodeURIComponent(team) + "/activity?" + params;
  const { data, error, mutate, isValidating } = useSWR<HistoryPage>(
    [url, org, user],
    async () => {
      const response = await fetch(url, { cache: "no-store" });
      if (!response.ok) throw Error("Activity unavailable");
      return response.json();
    },
    {
      shouldRetryOnError: false,
      dedupingInterval: 0,
      refreshInterval: before ? 0 : 30000,
    },
  );
  const change = (key: keyof typeof empty, value: string) => {
    setFilters({ ...filters, [key]: value });
    go([]);
  };
  const next = data?.next;
  return (
    <>
      <div className="grid grid-cols-2 gap-2 text-xs font-medium">
        <label className="min-w-0">
          Project
          <select
            value={filters.project}
            onChange={(e) => change("project", e.target.value)}
          >
            <option value="">All projects</option>
            {projects.map((p) => (
              <option key={p.id} value={p.id}>
                {p.name}
              </option>
            ))}
          </select>
        </label>
        <label className="min-w-0">
          Event type
          <select
            value={filters.category}
            onChange={(e) => change("category", e.target.value)}
          >
            <option value="all">All events</option>
            <option value="builds">Builds</option>
            <option value="queries">Server SQL</option>
            {Object.entries(outcomeLabels).map(([key, label]) => (
              <option key={key} value={key}>
                {label}
              </option>
            ))}
            <option value="timed">Timed SQL successes</option>
            <option value="failures">Failures</option>
            <option value="reviews">PR reviews</option>
            <option value="exports">Exports</option>
            <option value="access">CI access</option>
          </select>
        </label>
        <label className="min-w-0">
          UTC date
          <Input
            type="date"
            className="mt-1 text-xs"
            value={filters.day}
            onChange={(e) => change("day", e.target.value)}
          />
        </label>
        <label className="min-w-0">
          GitHub run ID
          <Input
            inputMode="numeric"
            maxLength={20}
            className="mt-1"
            placeholder="Any run"
            value={filters.run}
            onChange={(e) => {
              if (/^\d*$/.test(e.target.value)) change("run", e.target.value);
            }}
          />
        </label>
      </div>
      <div className="flex flex-wrap gap-2 items-center">
        <Button
          variant="outline"
          size="sm"
          onClick={() => {
            go([]);
            setFilters(empty);
          }}
        >
          Clear filters
        </Button>
        {data?.events.length && !error ? (
          <Button
            size="sm"
            variant="outline"
            onClick={() => savePage(data.events)}
          >
            Save page .jsonl
          </Button>
        ) : null}
        <div className="grow" />
        <Button
          size="icon-sm"
          variant="ghost"
          aria-label="Refresh activity"
          onClick={() => mutate()}
        >
          <RefreshCw className={isValidating ? "animate-spin" : ""} />
        </Button>
      </div>
      {error ? (
        <p role="alert">Activity unavailable. Check team access and refresh.</p>
      ) : !data ? (
        <p role="status">Loading events…</p>
      ) : (
        <>
          {data.events.length ? (
            <ol
              key={url}
              className="max-h-[42dvh] overflow-y-auto"
              aria-label="Project events"
            >
              {data.events.map((e) => (
                <Row key={e.id} event={e} />
              ))}
            </ol>
          ) : (
            <p role="status">No events match these filters.</p>
          )}
          <div className="flex items-center justify-between gap-2">
            <Button
              size="sm"
              variant="outline"
              disabled={!before}
              onClick={() => go(pages.slice(0, -1))}
            >
              Newer
            </Button>
            <span className="text-xs">Page {pages.length + 1}</span>
            <Button
              size="sm"
              variant="outline"
              disabled={!next}
              onClick={() => next && go([...pages, next])}
            >
              Older
            </Button>
          </div>
        </>
      )}
    </>
  );
}
function Panel({ chart, ...props }: Props & { chart: boolean }) {
  const [selected, select] = useState<typeof empty | null>(null);
  const overview = chart && !selected;
  return (
    <>
      <DialogHeader>
        <DialogTitle>{overview ? "Team trends" : "Team activity"}</DialogTitle>
        <DialogDescription>
          {overview
            ? "UTC days including today so far. Choose a metric and open any day to see its events."
            : "Builds, server SQL, reviews and prepared exports. The first page refreshes every 30 seconds."}
        </DialogDescription>
      </DialogHeader>
      {chart && (
        <div className="min-w-0" hidden={!overview}>
          <TeamTrends
            {...props}
            inspect={(choice) => select({ ...empty, ...choice })}
          />
        </div>
      )}
      {selected && (
        <Button variant="outline" size="sm" onClick={() => select(null)}>
          Back to trends
        </Button>
      )}
      {!overview && <Timeline {...props} initial={selected ?? empty} />}
    </>
  );
}
export default function ActivityLog(props: Props) {
  return (
    <div className="flex flex-wrap gap-2">
      {[false, true].map((chart) => (
        <Dialog key={String(chart)}>
          <DialogTrigger render={<Button variant="outline" size="sm" />}>
            {chart ? (
              <>
                <ChartNoAxesColumn />
                Trends
              </>
            ) : (
              <>
                <Activity />
                Activity log
              </>
            )}
          </DialogTrigger>
          <DialogContent className="max-h-[90dvh] overflow-y-auto sm:max-w-xl">
            <SWRConfig
              key={JSON.stringify([props.user, props.org, props.team])}
              value={{ provider: () => new Map() }}
            >
              <Panel {...props} chart={chart} />
            </SWRConfig>
          </DialogContent>
        </Dialog>
      ))}
    </div>
  );
}
