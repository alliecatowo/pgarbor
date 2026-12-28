// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import CloudCapacity from "./cloud-capacity";
import { ChartColumn, Download, RefreshCw } from "lucide-react";
import { Button } from "./ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "./ui/dialog";

const scopes = {
  project: "My project",
  preview: "Preview SQL",
  migration: "Migration tests",
  github: "GitHub Actions",
  editor: "Editing another project",
  review: "Reviewing another preview",
  unclassified: "Earlier requests",
};
const channels = {
  sql: "SQL results and errors",
  file: "Database downloads",
  backup: "Encrypted GitHub exports",
  monitor: "Monitoring scrapes",
  api: "Other account API",
};
type Channel = keyof typeof channels;
const channelKeys = Object.keys(channels) as Channel[];
const parts = {
  current_bytes: ["Current file", "bg-emerald-600"],
  history_bytes: ["Save history", "bg-sky-600"],
  checkpoint_bytes: ["Protected checkpoint", "bg-violet-500"],
  preview_bytes: ["Database previews", "bg-amber-500"],
  staged_bytes: ["Tested migration", "bg-rose-500"],
};
type Scope = keyof typeof scopes;
type Part = keyof typeof parts;
export type Usage = {
  today: string;
  report_id: string;
  since: string;
  transfer_start?: string;
  transfers?: { day: string; scope: Channel; bytes: number }[];
  daily_limit: number;
  recorded_today: number;
  used: number;
  storage: null | Record<Part | "total_bytes" | "active_previews", number>;
  requests: {
    day: string;
    scope: Scope;
    requests: number;
    timed: number;
    cpu_ms: number | null;
    wall_ms: number | null;
  }[];
  samples: {
    day: string;
    mean_bytes: number;
    peak_bytes: number;
    samples: number;
  }[];
};
const size = (bytes: number) =>
  bytes < 1024
    ? bytes + " B"
    : bytes < 1048576
      ? (bytes / 1024).toFixed(1) + " KiB"
      : (bytes / 1048576).toFixed(2) + " MiB";
const categories = Object.keys(scopes) as Scope[];
const images = Object.keys(parts) as Part[];
function Report({ data }: { data: Usage }) {
  const { today, storage, used, daily_limit: limit } = data;
  const [period, range] = useState(7);
  const [selected, pick] = useState(today);
  const days = Array.from({ length: 31 }, (_, i) => {
    const day = new Date(Date.parse(today) + (i - 30) * 86400000)
      .toISOString()
      .slice(0, 10);
    const requests = data.requests.filter((r) => r.day === day);
    const transfers = data.transfers?.filter((t) => t.day === day) ?? [];
    const measured = Boolean(data.transfer_start && day >= data.transfer_start);
    const responseBytes = transfers.reduce((sum, t) => sum + t.bytes, 0);
    const total = requests.reduce((n, r) => n + r.requests, 0);
    const sample = data.samples.find((s) => s.day === day);
    const timed = requests.reduce((n, r) => n + r.timed, 0);
    const cpu = requests.reduce((n, r) => n + (r.cpu_ms ?? 0), 0);
    const wall = requests.reduce((n, r) => n + (r.wall_ms ?? 0), 0);
    return {
      day,
      total,
      requests,
      sample,
      timed,
      cpu,
      wall,
      transfers,
      measured,
      responseBytes,
      covered: day >= data.since,
    };
  });
  const visible = days.slice(-period);
  const focus = visible.find((d) => d.day === selected) ?? days[30];
  function exportCsv() {
    const rows = [
      [
        "day_utc",
        "requests",
        ...categories,
        "storage_samples",
        "mean_image_bytes",
        "peak_image_bytes",
        "timed_requests",
        "sql_cpu_ms",
        "sql_wall_ms",
        "report_id",
        "transfer_full_day",
        ...channelKeys.map((k) => k + "_response_bytes"),
      ],
      ...days.map((d) => [
        d.day,
        d.covered ? d.total : "",
        ...categories.map((k) =>
          !d.covered
            ? ""
            : (d.requests.find((r) => r.scope === k)?.requests ?? 0),
        ),
        d.covered ? (d.sample?.samples ?? 0) : "",
        d.sample?.mean_bytes ?? "",
        d.sample?.peak_bytes ?? "",
        d.covered ? d.timed : "",
        d.timed ? d.cpu : "",
        d.timed ? d.wall : "",
        data.report_id,
        d.measured
          ? Number(d.day !== data.transfer_start && d.day !== today)
          : "",
        ...channelKeys.map((k) =>
          d.measured
            ? (d.transfers.find((t) => t.scope === k)?.bytes ?? 0)
            : "",
        ),
      ]),
    ];
    const a = document.createElement("a");
    a.href = URL.createObjectURL(
      new Blob([rows.map((row) => row.join(",")).join("\r\n") + "\r\n"], {
        type: "text/csv",
      }),
    );
    a.download = "pgarbor-usage-" + today + ".csv";
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 5000);
  }
  return (
    <>
      <div className="grid grid-cols-2 gap-3">
        <div className="rounded-xl border p-3">
          <p className="text-xs text-muted-foreground">Requests left today</p>
          <strong className="text-2xl tabular-nums">{limit - used}</strong>{" "}
          <small>of {limit}</small>
          <div className="mt-2 h-1.5 rounded bg-muted">
            <div
              className={
                "h-full rounded " +
                (used >= limit * 0.9 ? "bg-amber-500" : "bg-emerald-600")
              }
              style={{ width: (100 * (limit - used)) / limit + "%" }}
            />
          </div>
        </div>
        <div className="rounded-xl border p-3">
          <p className="text-xs text-muted-foreground">Retained databases</p>
          <strong className="text-xl tabular-nums">
            {size(storage?.total_bytes ?? 0)}
          </strong>
          <p className="text-xs">
            {storage?.active_previews ?? 0} of 2 previews active
          </p>
        </div>
      </div>
      {data.recorded_today !== used && (
        <p role="alert">
          Today’s recorded requests differ from the allowance counter. Refresh
          before exporting.
        </p>
      )}
      {used >= limit * 0.9 && (
        <p className="rounded-lg bg-amber-50 p-3 text-amber-950">
          Your allowance resets at 00:00 UTC. You can still run SQL in the
          browser editor.
        </p>
      )}
      <section className="grid gap-2">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <strong>{visible.reduce((n, r) => n + r.total, 0)} requests</strong>
          <div className="flex gap-1">
            {[7, 31].map((n) => (
              <Button
                key={n}
                size="sm"
                variant={period === n ? "secondary" : "ghost"}
                aria-pressed={period === n}
                onClick={() => {
                  range(n);
                  pick(today);
                }}
              >
                {n} days
              </Button>
            ))}
          </div>
        </div>
        <div className="flex h-24 gap-0.5" aria-label="Requests by UTC date">
          {visible.map((d) => {
            const title =
              d.day + " · " + (d.covered ? d.total + " requests" : "No data");
            return (
              <button
                type="button"
                key={d.day}
                aria-label={title}
                title={title}
                aria-pressed={d.day === focus.day}
                onClick={() => pick(d.day)}
                className="relative min-w-0 flex-1 rounded-sm bg-muted hover:bg-emerald-100 aria-pressed:ring-2 aria-pressed:ring-inset aria-pressed:ring-emerald-700"
              >
                <span
                  className="absolute inset-x-0 bottom-0 rounded-sm bg-emerald-600"
                  style={{
                    height: (100 * d.total) / limit + "%",
                    minHeight: d.total ? 3 : 0,
                  }}
                />
                {period === 7 && (
                  <span className="absolute inset-x-0 top-1 text-xs tabular-nums">
                    {d.covered ? d.total : "–"}
                  </span>
                )}
              </button>
            );
          })}
        </div>
        <div className="flex justify-between text-xs text-muted-foreground">
          <span>{visible[0].day}</span>
          <span>Today · UTC</span>
        </div>
        <div className="rounded-xl bg-muted/60 p-3" aria-live="polite">
          <strong>
            {focus.day} ·{" "}
            {focus.covered ? focus.total + " requests" : "No data"}
          </strong>
          {focus.requests.map((r) => (
            <div className="flex justify-between" key={r.scope}>
              <span>{scopes[r.scope]}</span>
              <span>{r.requests}</span>
            </div>
          ))}
          {focus.measured && (
            <div className="mt-3 border-t pt-2">
              <div className="flex justify-between gap-2 flex-wrap">
                <strong>Response data</strong>
                <span>{size(focus.responseBytes)}</span>
              </div>
              {focus.transfers.map((t) => (
                <div
                  key={t.scope}
                  className="flex justify-between gap-2 text-xs mt-1"
                >
                  <span>{channels[t.scope]}</span>
                  <span className="tabular-nums">{size(t.bytes)}</span>
                </div>
              ))}
              <small className="block mt-2 text-muted-foreground">
                Before compression. Updates can arrive late.
                {focus.day === data.transfer_start || focus.day === today
                  ? " Partial day."
                  : ""}
              </small>
            </div>
          )}
          {focus.total > 0 && (
            <div className="mt-3 border-t pt-2">
              <div className="flex flex-wrap justify-between gap-1">
                <strong>SQL compute</strong>
                <span>
                  {focus.timed} of {focus.total} timed
                </span>
              </div>
              {focus.timed > 0 && (
                <p className="tabular-nums">
                  {focus.cpu.toLocaleString()} ms CPU ·{" "}
                  {focus.wall.toLocaleString()} ms elapsed
                </p>
              )}
              {focus.timed < focus.total && (
                <small>
                  Partial coverage. Refresh for late measurements. Earlier
                  requests may have no timing.
                </small>
              )}
            </div>
          )}
          <p className="mt-1 text-xs text-muted-foreground">
            {focus.sample
              ? size(focus.sample.mean_bytes) +
                " average · " +
                size(focus.sample.peak_bytes) +
                " peak · " +
                focus.sample.samples +
                " hourly samples"
              : "No storage samples for this date."}
          </p>
        </div>
        <small>
          Recorded requests include failed SQL, editor opens and your work on
          shared projects. Teammates use their own allowance. Metering began on{" "}
          {data.since} UTC.
        </small>
      </section>
      {storage && (
        <section className="grid gap-2">
          <strong>Storage now</strong>
          <div className="flex h-2 overflow-hidden rounded-full">
            {images.map((k) => (
              <span
                key={k}
                className={parts[k][1]}
                style={{
                  width: (100 * storage[k]) / storage.total_bytes + "%",
                }}
              />
            ))}
          </div>
          {images.map((k) => (
            <div key={k} className="flex items-center gap-2">
              <span className={"size-2 shrink-0 rounded-full " + parts[k][1]} />
              {parts[k][0]}
              <span
                className="ml-auto tabular-nums"
                title={storage[k] + " bytes"}
              >
                {size(storage[k])}
              </span>
            </div>
          ))}
          <small>
            Each database file can hold 1 MiB. Copies count separately until
            cleanup. Snapshots inside a file count once. Hourly samples can miss
            short-lived copies.
          </small>
        </section>
      )}
      <small>
        The CSV includes a stable reporting ID for matching exports from this
        account. Share it only with trusted recipients.
      </small>
      <div className="flex flex-wrap items-center justify-between gap-2">
        <a
          className="underline"
          href="/docs/platform/#track-account-usage"
          target="_blank"
          rel="noreferrer"
        >
          How usage works
        </a>
        <a
          className="underline"
          href="/docs/platform/#export-usage-to-databricks"
          target="_blank"
          rel="noreferrer"
        >
          Export to Databricks ↗
        </a>
        <Button
          disabled={data.recorded_today !== used}
          variant="outline"
          onClick={exportCsv}
        >
          <Download />
          Export 31 days
        </Button>
      </div>
    </>
  );
}
export async function loadUsage(
  owner: string,
  signal?: AbortSignal,
): Promise<Usage> {
  const res = await fetch("/api/free/usage", {
    headers: { "x-workspace-owner": owner },
    cache: "no-store",
    signal,
  });
  if (!res.ok) throw Error("Could not load usage.");
  return res.json();
}
export default function CloudUsage({
  owner,
  disabled,
}: {
  owner: string;
  disabled: boolean;
}) {
  const [open, toggle] = useState(false);
  const [data, set] = useState<Usage>();
  const [planning, plan] = useState(false);
  const [error, fail] = useState(false);
  const [busy, lock] = useState(false);
  async function refresh() {
    lock(true);
    fail(false);
    set(undefined);
    try {
      set(await loadUsage(owner));
    } catch {
      fail(true);
    } finally {
      lock(false);
    }
  }
  return (
    <>
      <Button
        variant="outline"
        disabled={disabled || busy}
        onClick={() => {
          plan(false);
          toggle(true);
          void refresh();
        }}
      >
        <ChartColumn />
        Usage
      </Button>
      <Dialog open={open} onOpenChange={toggle}>
        <DialogContent className="max-h-[90dvh] grid-cols-1 overflow-y-auto text-sm sm:max-w-xl">
          <DialogHeader>
            <DialogTitle>Account usage</DialogTitle>
            <DialogDescription>
              Free plan · $0 due · Daily reset at midnight UTC
            </DialogDescription>
          </DialogHeader>
          <div
            role="group"
            aria-label="Usage view"
            className="flex gap-1 flex-wrap"
          >
            <Button
              size="sm"
              variant={planning ? "outline" : "default"}
              aria-pressed={!planning}
              onClick={() => plan(false)}
            >
              History
            </Button>
            <Button
              size="sm"
              variant={planning ? "default" : "outline"}
              aria-pressed={planning}
              onClick={() => plan(true)}
            >
              Plan capacity
            </Button>
          </div>
          {(!planning || error) && (
            <Button
              className="justify-self-start"
              size="sm"
              variant="ghost"
              disabled={busy}
              onClick={() => void refresh()}
            >
              <RefreshCw />
              Refresh usage
            </Button>
          )}
          {busy && <p role="status">Loading usage…</p>}
          {error && (
            <p role="alert">Could not load usage. Refresh or sign in again.</p>
          )}
          {data && (
            <>
              <div
                hidden={planning}
                className={planning ? "hidden" : "grid grid-cols-1 gap-4"}
              >
                <Report data={data} />
              </div>
              <div hidden={!planning}>
                <CloudCapacity data={data} />
              </div>
            </>
          )}
        </DialogContent>
      </Dialog>
    </>
  );
}
