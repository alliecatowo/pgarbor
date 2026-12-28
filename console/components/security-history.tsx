// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import Link from "next/link";
import {
  Blocks,
  Download,
  History,
  KeyRound,
  Monitor,
  RefreshCw,
  Users,
  Database,
} from "lucide-react";
import { Button } from "./ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "./ui/dialog";

const areas = {
  Identity: KeyRound,
  Sessions: Monitor,
  Integrations: Blocks,
  Sharing: Users,
  Project: Database,
};
type Entry = {
  event: string;
  utc: string;
  area: keyof typeof areas;
  action: string;
  ref: string | null;
};

export default function SecurityHistory({
  owner,
  disabled,
}: {
  owner: string;
  disabled: boolean;
}) {
  const [open, toggle] = useState(false);
  const [busy, lock] = useState(false);
  const [error, fail] = useState(false);
  const [events, set] = useState<Entry[]>([]);
  const [area, choose] = useState("All");
  const [limit, show] = useState(20);
  const visible = events.filter((e) => area === "All" || e.area === area);
  async function refresh() {
    lock(true);
    fail(false);
    show(20);
    set([]);
    try {
      const res = await fetch("/api/free/security/events", {
        headers: { "x-workspace-owner": owner },
        cache: "no-store",
      });
      if (!res.ok) throw Error();
      const data = await res.json();
      if (data.version !== 1 || !Array.isArray(data.events)) throw Error();
      set(data.events);
    } catch {
      fail(true);
    } finally {
      lock(false);
    }
  }
  function download() {
    const body = JSON.stringify({ version: 1, area, events: visible }, null, 2);
    const a = document.createElement("a");
    a.href = URL.createObjectURL(
      new Blob([body + "\n"], { type: "application/json" }),
    );
    a.download =
      "pgarbor-security-" +
      area.toLowerCase() +
      "-" +
      new Date().toISOString().slice(0, 10) +
      ".json";
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 5000);
  }
  return (
    <>
      <Button
        disabled={disabled || busy}
        variant="outline"
        onClick={() => {
          choose("All");
          toggle(true);
          void refresh();
        }}
      >
        <History />
        Security history
      </Button>
      <Dialog
        open={open}
        onOpenChange={(value) => {
          toggle(value);
          if (!value) set([]);
        }}
      >
        <DialogContent className="grid-cols-1 max-h-[90dvh] overflow-auto sm:max-w-xl">
          <DialogHeader>
            <DialogTitle>Security history</DialogTitle>
            <DialogDescription>
              Up to 200 recent account and project changes, newest first. Times
              are in UTC. Keep exported records private.
            </DialogDescription>
          </DialogHeader>
          <div className="flex flex-wrap items-center justify-between gap-2">
            <label className="text-sm">
              Show
              <select
                aria-label="Filter security history"
                className="ml-2 rounded-md border px-2 py-1.5"
                value={area}
                onChange={(e) => {
                  choose(e.target.value);
                  show(20);
                }}
              >
                {["All", ...Object.keys(areas)].map((value) => (
                  <option key={value} value={value}>
                    {value}
                  </option>
                ))}
              </select>
            </label>
            <Button
              variant="outline"
              size="sm"
              disabled={busy}
              onClick={() => void refresh()}
            >
              <RefreshCw />
              Refresh
            </Button>
          </div>
          {busy ? (
            <p role="status">Loading changes…</p>
          ) : error ? (
            <p role="alert">
              Unable to read history. Refresh or sign in again.
            </p>
          ) : visible.length === 0 ? (
            <p className="text-sm text-muted-foreground">
              No events in this view.
            </p>
          ) : (
            <>
              <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-muted-foreground">
                <span role="status">
                  {visible.length} of {events.length} events
                </span>
                <Button size="sm" variant="outline" onClick={download}>
                  <Download />
                  Export JSON ({visible.length})
                </Button>
              </div>
              <ol aria-label="Security events" className="grid divide-y">
                {visible.slice(0, limit).map((e) => {
                  const Icon = areas[e.area] ?? History;
                  return (
                    <li
                      className="flex items-start gap-3 py-3 text-sm"
                      key={e.event}
                    >
                      <span className="rounded-md bg-muted p-2">
                        <Icon aria-hidden size={16} />
                      </span>
                      <div className="grid min-w-0 gap-1">
                        <strong className="font-medium">{e.action}</strong>
                        <div className="flex flex-wrap gap-x-2 gap-y-1 text-xs text-muted-foreground">
                          <time dateTime={e.utc}>
                            {e.utc.slice(0, 19).replace("T", " ")}
                          </time>
                          <span>{e.area}</span>
                          {e.ref && <code>{e.ref}</code>}
                        </div>
                      </div>
                    </li>
                  );
                })}
              </ol>
              {visible.length > limit && (
                <Button variant="outline" onClick={() => show(limit + 20)}>
                  Show older events
                </Button>
              )}
            </>
          )}
          <Link
            className="text-xs underline"
            href="/docs/platform/#review-security-history"
            target="_blank"
            rel="noopener noreferrer"
          >
            How to investigate an unfamiliar change ↗
          </Link>
        </DialogContent>
      </Dialog>
    </>
  );
}
