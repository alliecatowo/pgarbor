"use client";
import { TeamCaps } from "./team-caps";
import { ServerUsage, sumRuns } from "./server-usage";
import Plans from "./plans";
import { useState } from "react";
import useSWR from "swr";
import { Download, RefreshCw } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/badge";
import type { SandboxEvent } from "@/lib/sandbox-events";
import type { Statement } from "@/lib/usage";

const month = new Intl.DateTimeFormat("en-US", {
  month: "long",
  year: "numeric",
  timeZone: "UTC",
});
const bytes = (n: bigint) => n.toLocaleString("en-US") + " B";
type View = Statement & { sandbox?: SandboxEvent[] | null };
function save(view: View) {
  const report = { ...view };
  delete report.sandbox;
  const a = document.createElement("a");
  a.href = URL.createObjectURL(
    new Blob([JSON.stringify(report, null, 2)], { type: "application/json" }),
  );
  a.download = "pgarbor-usage-" + report.start.slice(0, 7) + ".json";
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 5000);
}
export const usageKey = (org: string, user: string, period = "current") =>
  [
    "/api/organizations/" + encodeURIComponent(org) + "/usage?period=" + period,
    user,
  ] as const;

export default function Usage({ org, user }: { org: string; user: string }) {
  const [period, setPeriod] = useState("current");
  const key = usageKey(org, user, period);
  const { data, error, isValidating, mutate } = useSWR<View | null>(
    key,
    async () => {
      const res = await fetch(key[0], { cache: "no-store" });
      if (res.status === 404) return null;
      if (!res.ok) throw Error("Usage unavailable");
      return res.json();
    },
    { dedupingInterval: 0, refreshInterval: 30000, shouldRetryOnError: false },
  );
  if (error)
    return (
      <div role="alert">
        Usage unavailable.{" "}
        <button className="underline" onClick={() => mutate()}>
          Retry
        </button>
      </div>
    );
  if (data === null) return null;
  const lines = data?.lines ?? [];
  const total = lines.reduce((n, l) => n + BigInt(l.bytes), BigInt(0));
  const held = lines.reduce((n, l) => n + BigInt(l.byteSeconds), BigInt(0));
  const prepared = lines.reduce((n, l) => n + BigInt(l.exportBytes), BigInt(0));
  const sql = sumRuns(lines.flatMap((l) => l.sqlDays));
  const built = lines.filter((l) => l.builtInPeriod);
  const measured = built.filter((l) => l.buildMs !== null);
  return (
    <section className="panel p-5" aria-label="Monthly usage">
      <div className="flex flex-wrap items-center gap-2">
        <h2>Monthly usage</h2>
        <Badge variant="secondary">Pilot · No charges</Badge>
        <div className="grow" />
        <select
          className="border px-2 py-1 text-sm rounded-md"
          aria-label="Usage period"
          value={period}
          onChange={(e) => setPeriod(e.target.value)}
        >
          <option value="current">This month</option>
          <option value="previous">Last month</option>
        </select>
        <Button
          size="icon-sm"
          variant="ghost"
          aria-label="Refresh usage"
          onClick={() => mutate()}
        >
          <RefreshCw className={isValidating ? "animate-spin" : ""} />
        </Button>
      </div>
      {!data ? (
        <p>Loading usage…</p>
      ) : (
        <>
          <p className="mt-2 text-sm text-muted-foreground">
            {month.format(new Date(data.start))} · Only pilot teams you belong
            to
            <small>Cutoff {data.end.slice(0, 19).replace("T", " ")} UTC</small>
          </p>
          {data.sandbox !== undefined && (
            <section
              aria-label="Test subscriptions"
              className="my-4 rounded-lg border p-3 text-xs"
            >
              <div className="flex flex-wrap items-center gap-2">
                <h3 className="text-sm font-semibold">Subscription events</h3>
                <Badge variant="outline">Stripe sandbox</Badge>
              </div>
              <p className="my-2 text-muted-foreground">
                Last 10 test events across all months, newest first. Delivery
                can be delayed. These events never change access or create
                charges.
              </p>
              {data.sandbox === null ? (
                <p role="alert">
                  Event history unavailable. Refresh usage to retry.
                </p>
              ) : !data.sandbox.length ? (
                <p>Waiting for the first verified event.</p>
              ) : (
                <ol className="divide-y">
                  {data.sandbox.map((event, i) => (
                    <li
                      key={i}
                      className="flex flex-wrap items-center justify-between gap-2 py-2"
                    >
                      <div>
                        <b className="capitalize">
                          {event.plan} ·{" "}
                          {event.term === "year" ? "Annual" : "Monthly"}
                        </b>
                        <div>
                          {event.action} · {event.status.replaceAll("_", " ")}
                          {event.ending && event.status !== "canceled"
                            ? " · Cancels at period end"
                            : ""}
                        </div>
                      </div>
                      <time
                        className="tabular-nums text-muted-foreground"
                        dateTime={event.created}
                      >
                        {event.created.slice(0, 19).replace("T", " ")} UTC
                      </time>
                    </li>
                  ))}
                </ol>
              )}
            </section>
          )}
          <TeamCaps
            key={"caps:" + org + ":" + user + ":" + data.start}
            statement={data}
            user={user}
            refresh={() => mutate()}
          />
          {sql.runs > 0 && (
            <ServerUsage
              key={"sql:" + org + ":" + user + ":" + data.start}
              lines={lines}
              total={sql}
            />
          )}
          {data.capacity && (
            <Plans
              observed={{
                ...data.capacity,
                projects: lines.length,
                compute_hours:
                  !sql.missing && built.length === measured.length
                    ? measured.reduce(
                        (sum, l) => sum + (l.buildMs ?? 0),
                        Number(sql.elapsedMs),
                      ) / 3600000
                    : null,
                storage_gb: Number(total) / 1e9,
                egress_gb: Number(prepared) / 1e9,
              }}
            />
          )}
          {lines.length === 0 ? (
            <p className="mt-4 text-sm">
              No verified snapshots in this period.
            </p>
          ) : (
            <>
              <dl className="my-4 grid gap-3 sm:grid-cols-3">
                {[
                  [
                    "Stored at cutoff",
                    bytes(total),
                    lines.length + " verified",
                  ],
                  [
                    "Prepared exports",
                    bytes(prepared),
                    lines.reduce((n, l) => n + l.exports, 0) + " requests",
                  ],
                  [
                    "Successful build time",
                    built.length && !measured.length
                      ? "Unavailable"
                      : measured
                          .reduce((n, l) => n + (l.buildMs ?? 0), 0)
                          .toLocaleString("en-US") + " ms",
                    measured.length + " of " + built.length + " measured",
                  ],
                ].map(([title, value, hint]) => (
                  <div key={title} className="min-w-0 rounded-lg border p-3">
                    <dt className="text-xs text-muted-foreground">{title}</dt>
                    <dd className="my-1 break-words text-base font-semibold tabular-nums">
                      {value}
                    </dd>
                    <dd className="text-xs text-muted-foreground">{hint}</dd>
                  </div>
                ))}
              </dl>
              <p className="mb-3 break-words text-xs text-muted-foreground">
                Storage over time ·{" "}
                {(Number(held) / 1024 / 3600).toLocaleString("en-US", {
                  maximumFractionDigits: 3,
                })}{" "}
                KiB-hours
              </p>
              <details>
                <summary className="text-sm font-medium cursor-pointer">
                  Usage by project
                </summary>
                {lines.map((l) => (
                  <div key={l.project} className="my-3 text-sm">
                    <div className="flex flex-wrap justify-between gap-2">
                      <span className="break-all">
                        {l.team} / {l.name}
                      </span>
                      <span className="tabular-nums">
                        {bytes(BigInt(l.bytes))}
                      </span>
                    </div>
                    <div
                      className="mt-1 mb-2 h-1 rounded-full bg-muted"
                      aria-hidden="true"
                    >
                      <div
                        className="h-full rounded-full bg-emerald-600"
                        style={{ width: (100 * l.bytes) / Number(total) + "%" }}
                      />
                    </div>
                    <small>
                      {l.exports} export requests ·{" "}
                      {l.builtInPeriod
                        ? l.buildMs === null
                          ? "Build time unavailable"
                          : l.buildMs + " ms build"
                        : "Retained from an earlier month"}
                    </small>
                  </div>
                ))}
              </details>
              <div className="mt-4 flex flex-wrap items-center gap-3 border-t pt-3">
                <p className="flex-1 min-w-40 text-xs text-muted-foreground">
                  Prepared bytes include repeat requests. Download completion is
                  unknown. Build time excludes waiting and unsuccessful
                  attempts.
                </p>
                <Button
                  variant="outline"
                  size="sm"
                  disabled={isValidating}
                  onClick={() => save(data)}
                >
                  <Download />
                  Usage JSON
                </Button>
              </div>
            </>
          )}
        </>
      )}
    </section>
  );
}
