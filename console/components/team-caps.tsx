// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import useSWR, { SWRConfig } from "swr";
import { ChevronDown, History } from "lucide-react";
import type { Statement, TeamCap } from "@/lib/usage";
import type { CapChange } from "@/lib/limit-history";
import { runCalendar } from "@/lib/run-plan";
import { level } from "@/lib/limits";
import { Badge } from "./ui/badge";
import { Button } from "./ui/button";
import { MonthlyLimit } from "./monthly-limit";

const describe = (n: number | null) =>
  n === null ? "No cap" : n === 0 ? "Paused" : String(n);
function priority({ limit, used }: TeamCap) {
  if (limit === 0) return 0;
  if (limit === null) return 4;
  if (used >= limit) return 1;
  return level(used, limit) === "Near limit" ? 2 : 3;
}
function Changes({
  base,
  revision,
  org,
  user,
}: {
  base: string;
  revision: number;
  org: string;
  user: string;
}) {
  const [through, setThrough] = useState(revision);
  const url = base + "/run-limits?through=" + through;
  const { data, error, mutate } = useSWR<CapChange[]>(
    [url, org, user],
    async () => {
      const response = await fetch(url, { cache: "no-store" });
      if (!response.ok) throw Error();
      return response.json();
    },
    { shouldRetryOnError: false, refreshInterval: 30000, dedupingInterval: 0 },
  );
  if (error)
    return (
      <p role="alert">
        History unavailable.{" "}
        <button className="underline" onClick={() => void mutate()}>
          Retry
        </button>
      </p>
    );
  if (!data) return <p role="status">Loading history…</p>;
  const oldest = data.at(-1)?.revision ?? 1;
  return (
    <div className="mt-2 border-t pt-3">
      <h5 className="flex items-center gap-1.5 font-medium">
        <History size={14} />
        Cap history through revision {revision}
      </h5>
      <ol className="my-2 divide-y">
        {data.map((change) => (
          <li className="py-2" key={change.revision}>
            <div className="flex flex-wrap justify-between gap-1">
              <b>
                #{change.revision} · {describe(change.before)} →{" "}
                {describe(change.after)}
              </b>
              <time dateTime={change.at}>
                {change.at.slice(0, 19).replace("T", " ")} UTC
              </time>
            </div>
            <span className="break-all text-muted-foreground">
              Actor ID · {change.actor}
            </span>
          </li>
        ))}
      </ol>
      <div className="flex flex-wrap gap-2">
        {through < revision && (
          <Button
            variant="outline"
            size="sm"
            onClick={() => setThrough(Math.min(revision, through + 10))}
          >
            Newer changes
          </Button>
        )}
        {oldest > 1 && (
          <Button
            variant="outline"
            size="sm"
            onClick={() => setThrough(oldest - 1)}
          >
            Older changes
          </Button>
        )}
      </div>
    </div>
  );
}

function TeamRow({
  cap,
  statement,
  user,
  project,
  refresh,
}: {
  cap: TeamCap;
  statement: Statement;
  user: string;
  project: string;
  refresh: () => Promise<unknown>;
}) {
  const [open, setOpen] = useState(false);
  const [message, setMessage] = useState("");
  const base = "/api/teams/" + encodeURIComponent(cap.teamId);
  const rank = priority(cap);
  const reset = new Date(statement.start);
  reset.setUTCMonth(reset.getUTCMonth() + 1);
  return (
    <details
      className="group rounded-lg border text-xs"
      onToggle={(event) => {
        if (event.target === event.currentTarget)
          setOpen(event.currentTarget.open);
      }}
    >
      <summary className="flex cursor-pointer flex-wrap items-center gap-2 p-3 [&::-webkit-details-marker]:hidden">
        <span className="min-w-0 flex-1 break-all text-sm font-medium">
          {cap.team}
        </span>
        <span className="tabular-nums">
          {cap.used}
          {cap.limit !== null && cap.limit > 0 ? " / " + cap.limit : ""} runs
        </span>
        <Badge
          variant={rank <= 1 ? "destructive" : "secondary"}
          className={rank === 2 ? "bg-amber-100 text-amber-900" : ""}
        >
          {["Paused", "Cap reached", "Near cap", "Available", "No cap"][rank]}
        </Badge>
        <ChevronDown size={14} className="group-open:rotate-180" />
      </summary>
      {open && (
        <div className="px-3 pb-3 space-y-3">
          <div className="break-all text-muted-foreground">
            Team ID · {cap.teamId}
          </div>
          {statement.capacity && (
            <MonthlyLimit
              key={"edit-" + cap.revision}
              calendar={runCalendar(statement, cap.teamId)}
              month={{
                ...cap,
                editable: statement.canEditLimits,
                reset: reset.toISOString(),
              }}
              url={base + "/query?project=" + project}
              refresh={refresh}
              setMessage={setMessage}
            />
          )}
          {message && <p role="alert">{message}</p>}
          {cap.revision > 0 ? (
            <SWRConfig
              key={"history-" + cap.revision}
              value={{ provider: () => new Map() }}
            >
              <Changes
                revision={cap.revision}
                org={statement.organizationId}
                user={user}
                base={base}
              />
            </SWRConfig>
          ) : (
            <p>No recorded cap changes before this cutoff.</p>
          )}
        </div>
      )}
    </details>
  );
}

export function TeamCaps({
  statement,
  user,
  refresh,
}: {
  statement: Statement;
  user: string;
  refresh: () => Promise<unknown>;
}) {
  const caps = statement.runLimits;
  if (
    !caps?.length ||
    (!statement.canEditLimits && !caps.some((c) => c.used || c.revision))
  )
    return null;
  const projects = new Map(statement.lines.map((l) => [l.teamId, l.project]));
  return (
    <section aria-label="Team run limits" className="mt-4 space-y-2">
      <h3 className="text-sm font-semibold">Team run limits</h3>
      <p className="text-xs text-muted-foreground">
        {statement.capacity
          ? "Monthly server runs across each team’s projects. Open a team to review its cap."
          : "Limits at month end. Open a team for changes up to that cutoff."}
      </p>
      {[...caps]
        .sort((a, b) => priority(a) - priority(b))
        .map((cap) => (
          <TeamRow
            key={cap.teamId}
            cap={cap}
            user={user}
            statement={statement}
            project={projects.get(cap.teamId)!}
            refresh={refresh}
          />
        ))}
    </section>
  );
}
