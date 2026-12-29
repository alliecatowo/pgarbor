// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { Activity, RefreshCw, Download } from "lucide-react";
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
type Event = {
  editor?: string;
  reviewer?: string;
  preview?: string;
  repository?: string;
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
const hour = (seconds: number) => Math.floor(seconds / 3600);
const timestamp = (seconds: number) =>
  new Date(seconds * 1000).toISOString().slice(5, 19).replace("T", " ");
const issue = (event: Event) =>
  event.outcome !== "ok" && event.outcome !== "pending";

export default function CloudActivity({
  owner,
  disabled,
  revision,
}: {
  revision: number;
  owner: string;
  disabled: boolean;
}) {
  const [open, toggle] = useState(false);
  const [usage, set] = useState<Usage>();
  const [error, fail] = useState("");
  const [busy, lock] = useState(false);
  const [errorsOnly, filter] = useState(false);
  const [selected, select] = useState<number>();
  async function refresh() {
    lock(true);
    fail("");
    select(undefined);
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
  const latest = hour(usage?.now ?? 0);
  const buckets = Array.from({ length: 24 }, (_, i) => {
    const time = latest - 23 + i;
    const items = events.filter((e) => hour(e.started) === time);
    return { time, total: items.length, failed: items.filter(issue).length };
  });
  const peak = Math.max(1, ...buckets.map((b) => b.total));
  const visible = events.filter(
    (e) =>
      (selected === undefined || hour(e.started) === selected) &&
      (!errorsOnly || issue(e)),
  );
  function download() {
    const link = document.createElement("a");
    link.href = URL.createObjectURL(
      new Blob([JSON.stringify(usage, null, 2)], { type: "application/json" }),
    );
    link.download = "pgarbor-activity.json";
    link.click();
    setTimeout(() => URL.revokeObjectURL(link.href), 5000);
  }
  return (
    <>
      <Button
        variant="outline"
        disabled={disabled || busy}
        onClick={() => {
          filter(false);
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
              {usage.used >= 108 && (
                <p
                  role="status"
                  className="rounded-lg bg-amber-50 p-3 text-amber-950"
                >
                  {120 - usage.used} requests left today. You can keep working
                  in the browser editor.
                </p>
              )}
              <section>
                <div className="flex items-center justify-between gap-1">
                  <strong>Hourly activity</strong>
                  <small className="text-red-700">
                    {buckets.reduce((n, b) => n + b.failed, 0)} errors
                  </small>
                </div>
                <div
                  className="mt-2 flex h-24 items-stretch gap-0.5"
                  aria-label="Hourly requests in UTC"
                >
                  {buckets.map((b) => {
                    const title =
                      timestamp(b.time * 3600).slice(0, 11) +
                      " UTC · " +
                      b.total +
                      " requests · " +
                      b.failed +
                      " errors";
                    return (
                      <button
                        key={b.time}
                        aria-pressed={selected === b.time}
                        aria-label={title}
                        title={title}
                        className="relative min-w-0 flex-1 rounded bg-muted hover:bg-emerald-100 aria-pressed:ring-2 aria-pressed:ring-emerald-700"
                        onClick={() =>
                          select(selected === b.time ? undefined : b.time)
                        }
                      >
                        <span
                          className="absolute inset-x-0 bottom-0 rounded bg-emerald-700"
                          style={{ height: (b.total / peak) * 100 + "%" }}
                        />
                        <span
                          className="absolute inset-x-0 bottom-0 rounded bg-red-500"
                          style={{ height: (b.failed / peak) * 100 + "%" }}
                        />
                      </button>
                    );
                  })}
                </div>
                <div className="flex justify-between mt-1 text-xs text-muted-foreground">
                  <span>23 hours ago</span>
                  <span>This hour</span>
                </div>
              </section>
              <div className="flex flex-wrap items-center justify-between gap-2">
                <strong>
                  {selected === undefined
                    ? "Recent requests"
                    : timestamp(selected * 3600).slice(0, 11) + " UTC"}
                </strong>
                {selected !== undefined && (
                  <Button
                    size="sm"
                    variant="ghost"
                    onClick={() => select(undefined)}
                  >
                    All hours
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
              <div
                className="max-h-56 overflow-auto divide-y text-xs"
                aria-label="Request list"
              >
                {visible.map((e, i) => (
                  <div
                    key={i}
                    className="flex flex-wrap items-center justify-between gap-2 py-2"
                  >
                    <div>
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
                        {e.repository && (
                          <small className="block break-all">
                            Repository · {e.repository}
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
                Last 240 requests for this project. Team editors use their own
                daily allowance. Timings cover the compute call. Row counts
                include rows beyond the display limit. SQL text and results stay
                out of this log.
              </p>
            </>
          )}
          {open && <TokenAccess owner={owner} revision={revision} />}
          <div className="flex flex-wrap justify-end gap-2">
            <Button variant="outline" onClick={refresh} disabled={busy}>
              <RefreshCw />
              Refresh
            </Button>
            <Button disabled={!usage} onClick={download}>
              <Download />
              Export JSON
            </Button>
          </div>
        </DialogContent>
      </Dialog>
    </>
  );
}
