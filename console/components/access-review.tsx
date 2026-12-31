// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useEffect, useState } from "react";
import { Download, RefreshCw, ShieldCheck } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "./ui/dialog";

const groups = [
  "All",
  "People",
  "Apps",
  "Automation",
  "Save grants",
  "Within 24h",
] as const;
type Filter = (typeof groups)[number];
type Report = {
  project: string;
  organization: string | null;
  requireTeamSso: boolean;
  captured: number;
  revision: number;
  pausedSince: number | null;
  protectedBranches: string[];
  grants: {
    group: string;
    principal: string;
    access: string;
    scope: string;
    expires: number | null;
    save: boolean;
    paused: boolean;
  }[];
};
const date = (time: number) => new Date(time * 1000).toLocaleString();

function download(report: Report) {
  const link = document.createElement("a");
  link.href = URL.createObjectURL(
    new Blob([JSON.stringify(report, null, 2)], { type: "application/json" }),
  );
  link.download = "pgarbor-access-" + report.captured + ".json";
  link.click();
  setTimeout(() => URL.revokeObjectURL(link.href), 30000);
}

function Inventory({ report }: { report: Report }) {
  const [filter, select] = useState<Filter>("All");
  const [search, find] = useState("");
  const rows = report.grants.filter((g) => {
    const matches = [g.principal, g.scope, g.access]
      .join(" ")
      .toLowerCase()
      .includes(search.trim().toLowerCase());
    return (
      matches &&
      (filter === "All" ||
        g.group === filter ||
        (filter === "Save grants" && g.save) ||
        (filter === "Within 24h" &&
          g.expires !== null &&
          g.expires <= report.captured + 86400))
    );
  });
  return (
    <>
      <section className="rounded-xl border bg-muted/40 p-3 grid gap-2 text-sm break-words">
        <strong>
          {report.project} · r{report.revision}
        </strong>
        <div>
          {report.organization
            ? report.organization +
              " · " +
              (report.requireTeamSso
                ? "Team SSO required"
                : "Personal accounts allowed")
            : "No organization"}
        </div>
        <div>
          Owner-only saves ·{" "}
          {report.protectedBranches.join(", ") || "No protected branches"}
        </div>
        {report.pausedSince && (
          <p className="rounded-lg bg-amber-100 p-2 text-amber-950">
            Integrations paused since {date(report.pausedSince)}. Team access
            continues.
          </p>
        )}
        <small>
          Captured {date(report.captured)}. Save grants remain subject to
          project branch protection. Preview copies have separate access.
        </small>
      </section>
      <div
        className="flex flex-wrap gap-1"
        role="group"
        aria-label="Filter access"
      >
        {groups.map((g) => (
          <Button
            type="button"
            size="sm"
            key={g}
            variant={filter === g ? "default" : "outline"}
            aria-pressed={g === filter}
            onClick={() => select(g)}
          >
            {g}
          </Button>
        ))}
      </div>
      <Input
        type="search"
        aria-label="Search access"
        placeholder="Find a person, team, repo or branch"
        value={search}
        onChange={(e) => find(e.target.value)}
      />
      <p className="text-sm" aria-live="polite">
        {rows.length} of {report.grants.length} entries
      </p>
      <ul aria-label="Project access" className="divide-y text-sm min-w-0">
        {rows.map((g, i) => (
          <li key={i} className="py-3 grid gap-1 break-words">
            <div className="flex flex-wrap items-center gap-2">
              <span className="rounded-md bg-muted px-2 py-1 text-xs">
                {g.group}
              </span>
              <strong>{g.access}</strong>
              {g.paused && <span className="text-amber-800">Paused</span>}
            </div>
            <span>{g.principal}</span>
            <span className="text-muted-foreground">{g.scope}</span>
            {g.expires !== null && <small>Expires {date(g.expires)}</small>}
          </li>
        ))}
      </ul>
      {!rows.length && (
        <p className="text-sm">
          {report.grants.length
            ? "No matching entries."
            : "No team memberships or external grants."}
        </p>
      )}
      <div className="grid gap-2 text-xs text-muted-foreground">
        <Button variant="outline" onClick={() => download(report)}>
          <Download />
          Export full review
        </Button>
        <p>
          JSON includes every entry, even filtered ones. Keep names, repository
          details and branch scopes private. Times are Unix seconds.
        </p>
        <p>
          Manage people in Organizations &amp; teams. Pause or revoke external
          grants in Integrations. Check browser sessions separately in Account
          security.
        </p>
        <a
          className="underline"
          href="/docs/platform/#review-project-access"
          target="_blank"
          rel="noreferrer"
        >
          Access review guide ↗
        </a>
      </div>
    </>
  );
}

export function AccessReview({
  owner,
  disabled,
}: {
  owner: string;
  disabled: boolean;
}) {
  const [open, toggle] = useState(false);
  const [request, refresh] = useState(0);
  const [report, set] = useState<Report>();
  const [error, fail] = useState(false);
  useEffect(() => {
    if (!open) return;
    const abort = new AbortController();
    async function load() {
      try {
        const response = await fetch("/api/free/security/access", {
          headers: { "x-workspace-owner": owner },
          cache: "no-store",
          signal: abort.signal,
        });
        if (!response.ok) throw Error();
        const data = await response.json();
        if (!abort.signal.aborted) set(data);
      } catch {
        if (!abort.signal.aborted) fail(true);
      }
    }
    void load();
    return () => abort.abort();
  }, [owner, open, request]);
  function reload() {
    set(undefined);
    fail(false);
    refresh((v) => v + 1);
  }
  return (
    <>
      <Button
        variant="outline"
        disabled={disabled}
        onClick={() => {
          reload();
          toggle(true);
        }}
      >
        <ShieldCheck />
        Access review
      </Button>
      <Dialog open={open} onOpenChange={toggle}>
        <DialogContent className="max-h-[90dvh] overflow-auto grid-cols-1 sm:max-w-xl">
          <DialogHeader>
            <DialogTitle>Access review</DialogTitle>
            <DialogDescription>
              Team memberships and grants to this project and its previews.
              Refresh after making changes.
            </DialogDescription>
          </DialogHeader>
          <Button
            size="sm"
            variant="outline"
            disabled={!report && !error}
            onClick={reload}
          >
            <RefreshCw />
            Refresh review
          </Button>
          {error ? (
            <p role="alert">
              Could not verify access. Refresh Projects and sign in again.
            </p>
          ) : report ? (
            <Inventory report={report} />
          ) : (
            <p role="status">Checking permissions…</p>
          )}
        </DialogContent>
      </Dialog>
    </>
  );
}
