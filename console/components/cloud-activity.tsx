// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { ActivityChart } from "./activity-chart";
import {
  connectionActivity,
  incidentReport,
  matchesRequest,
  type RunContext,
  conditions,
  healthSignals,
  inCondition,
  type Condition,
  issue,
  trends,
  summarize,
  type Period,
  type Metric,
} from "@/lib/activity-trends";
import { useState } from "react";
import { Activity, RefreshCw, Download } from "lucide-react";
import { Input } from "./ui/input";
import TokenAccess from "./token-access";
import { Button } from "./ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "./ui/dialog";

const labels = {
  open: "Open editor",
  run: "Run",
  save: "Run & save",
  snapshot: "Snapshot",
  fork: "New branch",
  restore: "Restore as branch",
  rewind: "Rewind branch",
};
const outcomes = {
  ok: "Success",
  failed: "Failed",
  conflict: "Conflict",
  unavailable: "Unavailable",
  pending: "Pending",
};
type Event = RunContext & {
  cpuMs?: number | null;
  editor?: string;
  reviewer?: string;
  preview?: string;
  team?: string;
  branch?: string;
  started: number;
  source: "console" | "github" | "api";
  client?: string;
  operation: keyof typeof labels;
  outcome: keyof typeof outcomes;
  elapsed: number | null;
  rows: number | null;
};
type Usage = { used: number; now: number; bytes: number; events: Event[] };

const timestamp = (seconds: number) =>
  new Date(seconds * 1000).toISOString().slice(5, 19).replace("T", " ");
export default function CloudActivity({
  lastRun,
  owner,
  disabled,
  revision,
}: {
  revision: number;
  lastRun?: string;
  owner: string;
  disabled: boolean;
}) {
  const [open, toggle] = useState(false);
  const [usage, set] = useState<Usage>();
  const [error, fail] = useState("");
  const [busy, lock] = useState(false);
  const [errorsOnly, filter] = useState(false);
  const [selected, select] = useState<number>();
  const [connection, pickConnection] = useState("");
  const [source, chooseSource] = useState("");
  const [search, find] = useState("");
  const [order, sortBy] = useState("recent");
  const [metric, changeMetric] = useState<Metric>("requests");
  const [period, changePeriod] = useState<Period>("day");
  const [operation, chooseOperation] = useState("");
  const [signal, setSignal] = useState<Condition>();
  function reset() {
    setSignal(undefined);
    changeMetric("requests");
    changePeriod("day");
    chooseOperation("");
    chooseSource("");
    pickConnection("");
    find("");
    sortBy("recent");
    filter(false);
    select(undefined);
  }
  async function refresh() {
    lock(true);
    fail("");
    set(undefined);
    try {
      const response = await fetch("/api/free/activity", {
        headers: { "x-workspace-owner": owner },
        cache: "no-store",
      });
      if (!response.ok) throw Error();
      set(await response.json());
    } catch {
      fail("Could not load activity. Refresh or sign in again.");
    } finally {
      lock(false);
    }
  }
  const events = usage?.events ?? [];

  const apps = connectionActivity(events);
  const signals = healthSignals(events, usage?.now ?? 0);
  const matching = events.filter(
    (e) =>
      (!signal || inCondition(e, usage?.now ?? 0, signal)) &&
      (!operation || e.operation === operation) &&
      (!source || (e.editor || e.reviewer ? "team" : e.source) === source) &&
      (!connection || (e.source === "api" && e.client === connection)) &&
      matchesRequest(e, search),
  );
  const chart = trends(matching, usage?.now ?? 0, period, metric);
  const visible = matching.filter(
    (e) =>
      (selected === undefined ||
        (e.started >= selected && e.started < selected + chart.step)) &&
      (!errorsOnly || issue(e)),
  );
  if (order === "elapsed" || order === "cpuMs")
    visible.sort((a, b) => (b[order] ?? -1) - (a[order] ?? -1));
  const stats = summarize(visible);
  const filtered = !!(
    signal ||
    operation ||
    metric !== "requests" ||
    period !== "day" ||
    source ||
    connection ||
    search ||
    errorsOnly ||
    selected !== undefined ||
    order !== "recent"
  );
  function download(report = false) {
    if (!usage) return;
    const data = report ? incidentReport(usage.now, visible) : usage;
    const link = document.createElement("a");
    link.href = URL.createObjectURL(
      new Blob([JSON.stringify(data, null, 2)], { type: "application/json" }),
    );
    link.download = report ? "pgarbor-incident.json" : "pgarbor-activity.json";
    link.click();
    setTimeout(() => URL.revokeObjectURL(link.href), 5000);
  }
  return (
    <>
      <Button
        variant="outline"
        disabled={disabled || busy}
        onClick={() => {
          reset();
          toggle(true);
          void refresh();
        }}
      >
        <Activity />
        Activity
      </Button>
      <Dialog open={open} onOpenChange={toggle}>
        <DialogContent className="sm:max-w-2xl max-h-[90dvh] overflow-auto grid-cols-1 gap-4 sm:p-6">
          <DialogHeader>
            <DialogTitle>Cloud SQL activity</DialogTitle>
            <DialogDescription>
              Requests reset at midnight UTC. Viewing activity is free.
            </DialogDescription>
          </DialogHeader>
          {busy && <p role="status">Loading activity…</p>}
          {error && <p role="alert">{error}</p>}
          {usage && (
            <>
              <div className="grid grid-cols-2 gap-3">
                <div className="rounded-xl border p-3">
                  <p className="text-xs text-muted-foreground">
                    Requests today
                  </p>
                  <strong className="text-lg tabular-nums">
                    {usage.used} / 120
                  </strong>
                  <div className="h-1.5 rounded-full bg-muted mt-2">
                    <div
                      className="h-full rounded-full bg-emerald-700"
                      style={{ width: (usage.used / 120) * 100 + "%" }}
                    />
                  </div>
                </div>
                <div className="rounded-xl border p-3">
                  <p className="text-xs text-muted-foreground">Current file</p>
                  <strong className="text-lg tabular-nums">
                    {Math.ceil(usage.bytes / 1024)} KiB
                  </strong>
                  <div className="h-1.5 rounded-full bg-muted mt-2">
                    <div
                      className="h-full rounded-full bg-sky-700"
                      style={{ width: (usage.bytes / 1048576) * 100 + "%" }}
                    />
                  </div>
                </div>
              </div>
              {(signals.length > 0 || usage.bytes >= 1048576 * 0.9) && (
                <section
                  className="grid gap-2 rounded-lg bg-amber-50 p-3 text-sm text-amber-950"
                  aria-label="Project warnings"
                >
                  <strong>Project warnings · last 15 minutes</strong>
                  {usage.bytes >= 1048576 * 0.9 && (
                    <p>
                      Project file at least 90% full. Download a backup before
                      saving more data.
                    </p>
                  )}
                  {signals.map(({ condition, message }) => (
                    <div
                      key={condition}
                      className="flex flex-wrap items-center justify-between gap-2"
                    >
                      <p className="min-w-0 flex-1 basis-56">{message}</p>
                      <Button
                        size="sm"
                        variant="outline"
                        onClick={() => {
                          reset();
                          setSignal(condition);
                          changePeriod("hour");
                          if (condition === "slow") {
                            changeMetric("p95");
                            sortBy("elapsed");
                          }
                        }}
                      >
                        Inspect {conditions[condition].toLowerCase()}
                      </Button>
                    </div>
                  ))}
                  <a
                    className="underline"
                    target="_blank"
                    rel="noopener"
                    href="/docs/platform/#send-alerts-to-slack-or-a-webhook"
                  >
                    Set up background notifications ↗
                  </a>
                </section>
              )}
              {signal && (
                <p className="text-sm font-semibold">
                  {conditions[signal]} · last 15 minutes{" "}
                  {signal === "slow" && "· above 2 s"}
                </p>
              )}
              {usage.used >= 108 && (
                <p
                  role="status"
                  className="rounded-lg bg-amber-50 p-3 text-amber-950"
                >
                  {120 - usage.used} requests left today. You can keep working
                  in the browser editor.
                </p>
              )}
              {apps.length > 0 && (
                <details className="min-w-0 rounded-xl border p-3 text-sm">
                  <summary className="cursor-pointer font-semibold">
                    App connections ({apps.length})
                  </summary>
                  <p className="my-2 text-xs text-muted-foreground">
                    All retained requests, including revoked connections. Most
                    errors first. Choose a connection to reset filters and
                    inspect its requests. Check Integrations for live limits.
                  </p>
                  <div
                    className="grid max-h-64 gap-2 overflow-y-auto"
                    aria-label="Connection activity"
                    role="group"
                  >
                    {apps.map((a) => (
                      <button
                        type="button"
                        key={a.id}
                        aria-pressed={connection === a.id}
                        className="grid min-w-0 gap-1 rounded-lg border p-2 text-left text-xs hover:bg-muted aria-pressed:border-emerald-600"
                        onClick={() => {
                          reset();
                          chooseSource("api");
                          pickConnection(a.id);
                        }}
                      >
                        <strong className="break-all">{a.target}</strong>
                        <code className="break-all">{a.id}</code>
                        <span>
                          {a.requests} requests · {a.failed} errors ·{" "}
                          {a.requests - a.completed} pending · p95{" "}
                          {a.p95 === null ? "—" : a.p95 + " ms"}
                        </span>
                      </button>
                    ))}
                  </div>
                </details>
              )}
              {connection && (
                <div className="flex flex-wrap items-center gap-2 rounded-lg border p-2 text-xs">
                  <div className="min-w-0 flex-1 basis-44">
                    Selected connection{" "}
                    <code className="block break-all">{connection}</code>
                  </div>
                  <Button
                    variant="outline"
                    size="sm"
                    onClick={() => pickConnection("")}
                  >
                    All apps
                  </Button>
                </div>
              )}
              <div className="grid min-w-0 grid-cols-2 items-end gap-2 text-xs sm:grid-cols-[1fr_1fr_1fr_1.4fr]">
                <label className="grid gap-1">
                  Source
                  <select
                    value={source}
                    onChange={(e) => {
                      chooseSource(e.target.value);
                      pickConnection("");
                    }}
                    className="h-8 w-full min-w-0 rounded-lg border px-2"
                  >
                    <option value="">All sources</option>
                    <option value="console">Console</option>
                    <option value="api">App API</option>
                    <option value="github">GitHub Actions</option>
                    <option value="team">Team</option>
                  </select>
                </label>
                <label className="grid gap-1">
                  Operation
                  <select
                    value={operation}
                    onChange={(e) => chooseOperation(e.target.value)}
                    className="h-8 w-full min-w-0 rounded-lg border px-2"
                  >
                    <option value="">All operations</option>
                    {Object.entries(labels).map(([key, label]) => (
                      <option key={key} value={key}>
                        {label}
                      </option>
                    ))}
                  </select>
                </label>
                <label className="grid gap-1">
                  Sort requests
                  <select
                    value={order}
                    onChange={(e) => sortBy(e.target.value)}
                    className="h-8 w-full min-w-0 rounded-lg border px-2"
                  >
                    <option value="recent">Newest first</option>
                    <option value="elapsed">Slowest first</option>
                    <option value="cpuMs">Highest CPU</option>
                  </select>
                </label>
                <label className="grid min-w-0 gap-1">
                  Request ID or run URL
                  <Input
                    type="search"
                    autoComplete="off"
                    spellCheck={false}
                    placeholder="ID, prefix or GitHub run URL"
                    value={search}
                    onChange={(e) => find(e.target.value)}
                    className="font-mono"
                  />
                </label>
              </div>
              {lastRun && (
                <Button
                  size="sm"
                  variant="outline"
                  className="justify-self-start"
                  onClick={() => {
                    reset();
                    find(lastRun);
                  }}
                >
                  Find this tab’s last run
                </Button>
              )}
              <ActivityChart
                chart={chart}
                period={period}
                metric={metric}
                selected={selected}
                choose={select}
                changeMetric={changeMetric}
                changePeriod={(p) => {
                  changePeriod(p);
                  select(undefined);
                }}
              />
              <div className="flex flex-wrap items-center justify-between gap-2">
                <strong>
                  {selected === undefined
                    ? "All retained requests"
                    : timestamp(selected).slice(0, 11) + " UTC"}
                </strong>
                {selected !== undefined && (
                  <Button
                    size="sm"
                    variant="ghost"
                    onClick={() => select(undefined)}
                  >
                    All intervals
                  </Button>
                )}
                {filtered && (
                  <Button size="sm" variant="ghost" onClick={reset}>
                    Reset filters
                  </Button>
                )}
                <Button
                  size="sm"
                  variant={errorsOnly ? "default" : "outline"}
                  aria-pressed={errorsOnly}
                  onClick={() => filter(!errorsOnly)}
                >
                  Errors only
                </Button>
              </div>
              <dl
                aria-label="Matching requests"
                className="grid grid-cols-3 gap-2 rounded-lg bg-muted p-3 text-xs tabular-nums"
              >
                <div>
                  <dt>Matches</dt>
                  <dd className="font-semibold">
                    {visible.length} / {events.length}
                  </dd>
                </div>
                <div>
                  <dt>Compute p95</dt>
                  <dd className="font-semibold">
                    {stats.p95 === null ? "—" : stats.p95 + " ms"}
                  </dd>
                  <dd>{stats.timed} timed</dd>
                </div>
                <div>
                  <dt>Total CPU</dt>
                  <dd className="font-semibold">
                    {stats.measured ? stats.cpu + " ms" : "—"}
                  </dd>
                  <dd>{stats.measured} measured</dd>
                </div>
              </dl>
              <div
                key={JSON.stringify([
                  signal,
                  operation,
                  order,
                  source,
                  connection,
                  search,
                  selected,
                  errorsOnly,
                ])}
                className="max-h-64 overflow-auto divide-y text-xs"
                aria-label="Request list"
              >
                {visible.map((e, i) => (
                  <div
                    key={e.requestId ?? i}
                    className="flex flex-wrap items-center justify-between gap-2 py-2"
                  >
                    <div className="min-w-0 break-all">
                      <b>
                        {e.source === "api" && (
                          <span>
                            API · {e.client?.slice(0, 8)} / {e.branch} ·{" "}
                          </span>
                        )}
                        {e.source === "github" ? "GitHub Actions · " : ""}
                        {labels[e.operation]}
                      </b>
                      <div className="text-muted-foreground">
                        {timestamp(e.started)} UTC
                        {e.requestId && (
                          <code className="block select-all text-[11px]">
                            {e.requestId}
                          </code>
                        )}
                        {e.repository && (
                          <small className="block break-all">
                            Repository · {e.repository}
                          </small>
                        )}
                        {e.github && e.repository && (
                          <small className="block break-all">
                            <a
                              className="underline underline-offset-2"
                              target="_blank"
                              rel="noopener noreferrer"
                              href={`https://github.com/${e.repository}/actions/runs/${e.github.run}/attempts/${e.github.attempt}`}
                            >
                              Run {e.github.run} · Attempt {e.github.attempt} ↗
                            </a>
                            <span className="block">
                              main · Revision {e.github.revision}
                            </span>
                          </small>
                        )}
                        {e.preview && (
                          <small className="block break-all">
                            Preview · {e.preview}
                          </small>
                        )}
                        {e.reviewer && (
                          <div className="break-all">
                            Reviewer · {e.reviewer} · {e.team} / {e.branch}
                          </div>
                        )}
                        {e.editor && (
                          <div className="break-all">
                            Editor · {e.editor} · {e.team} / {e.branch}
                          </div>
                        )}
                      </div>
                    </div>
                    <div className="text-right">
                      <span
                        className={
                          issue(e) ? "text-red-700" : "text-emerald-800"
                        }
                      >
                        {e.outcome === "pending" && usage.now - e.started > 60
                          ? "Unconfirmed"
                          : outcomes[e.outcome]}
                      </span>
                      <div className="text-muted-foreground">
                        {e.elapsed !== null && e.elapsed + " ms"}
                        {e.cpuMs != null && " · " + e.cpuMs + " ms CPU"}
                        {e.rows !== null &&
                          " · " + e.rows + (e.rows === 1 ? " row" : " rows")}
                      </div>
                    </div>
                  </div>
                ))}
                {!visible.length && (
                  <p className="py-4 text-muted-foreground">
                    No matching requests.
                  </p>
                )}
              </div>
              <p className="text-xs text-muted-foreground">
                {events.length === 240 && "Showing the latest 240 requests. "}
                CPU readings can arrive later. Refresh to check. Team requests
                use the teammate’s allowance and omit CPU. Timings cover the
                compute call. Row counts include rows beyond the display limit.
                SQL text and results stay out of this log. Export JSON includes
                all retained events.
              </p>
            </>
          )}
          {usage && (
            <div className="flex flex-wrap items-center gap-2 rounded-lg border p-3">
              <p className="min-w-0 flex-1 basis-56 text-xs text-muted-foreground">
                Incident report · {visible.length} matching requests. Includes
                IDs, sources, operations, outcomes and timings. Review before
                sharing.
              </p>
              <Button
                variant="outline"
                size="sm"
                disabled={!visible.length}
                onClick={() => download(true)}
              >
                <Download />
                Download report
              </Button>
            </div>
          )}
          {open && <TokenAccess owner={owner} revision={revision} />}
          <div className="flex flex-wrap justify-end gap-2">
            <Button variant="outline" onClick={refresh} disabled={busy}>
              <RefreshCw />
              Refresh
            </Button>
            <Button disabled={!usage} onClick={() => download()}>
              <Download />
              Export JSON
            </Button>
          </div>
        </DialogContent>
      </Dialog>
    </>
  );
}
