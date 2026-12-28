// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { startWorker } from "@/lib/browser-engine";
import { useEffect, useState } from "react";
import {
  Check,
  ChevronsUpDown,
  Cloud,
  Database,
  GitBranch,
  HardDrive,
  Laptop,
  RefreshCw,
} from "lucide-react";
import { Button } from "./ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "./ui/dropdown-menu";
import type { Branch } from "./snapshots";
import { loadUsage, type Usage } from "./cloud-usage";

// The project endpoint checks owner and revision. Reading the directory here
// keeps opening a menu out of the customer's daily Cloud SQL allowance.
async function directory(read: () => Promise<ArrayBuffer>): Promise<Branch[]> {
  const image = await read();
  const worker = new Worker("/runtime/engine.js", { type: "module" });
  try {
    return await new Promise((resolve, reject) => {
      const timer = setTimeout(
        () => reject(Error("Branch lookup timed out.")),
        20000,
      );
      const fail = () => {
        clearTimeout(timer);
        reject(
          Error("Could not read branches. Refresh the project and try again."),
        );
      };
      worker.onerror = fail;
      worker.onmessage = ({ data }) => {
        if (
          data.error ||
          !Array.isArray(data.directory) ||
          !data.directory.some((b: Branch) => b.name === "main")
        )
          return fail();
        clearTimeout(timer);
        resolve(data.directory);
      };
      startWorker(worker, { image }, [image]);
    });
  } finally {
    worker.terminate();
  }
}

function Summary({ owner, bytes }: { owner: string; bytes: number }) {
  const [report, set] = useState<Usage>();
  const [error, fail] = useState(false);
  const [request, refresh] = useState(0);
  useEffect(() => {
    const abort = new AbortController();
    loadUsage(owner, abort.signal)
      .then((data) => {
        if (!abort.signal.aborted) set(data);
      })
      .catch(() => {
        if (!abort.signal.aborted) fail(true);
      });
    return () => abort.abort();
  }, [owner, request]);
  const days = report
    ? Array.from({ length: 7 }, (_, i) => {
        const date = new Date(Date.parse(report.today) + (i - 6) * 86400000)
          .toISOString()
          .slice(0, 10);
        const total = report.requests.reduce(
          (n, r) => n + (r.day === date ? r.requests : 0),
          0,
        );
        return { date, total, covered: date >= report.since };
      })
    : [];
  const peak = Math.max(1, ...days.map((d) => d.total));
  return (
    <section
      aria-label="Account overview"
      className="grid min-w-0 gap-4 rounded-xl border bg-white p-4 sm:grid-cols-3 sm:p-5"
    >
      <div>
        <div className="flex items-center gap-2 text-xs font-medium text-muted-foreground">
          <HardDrive size={15} />
          Project storage
        </div>
        <p className="my-2">
          <strong className="text-xl tabular-nums">
            {Math.ceil(bytes / 1024)} KiB
          </strong>{" "}
          <span className="text-xs text-muted-foreground">of 1 MiB</span>
        </p>
        <div className="h-1.5 rounded-full bg-muted">
          <div
            className="h-full rounded-full bg-emerald-700"
            style={{ width: Math.min(100, (bytes / 1048576) * 100) + "%" }}
          />
        </div>
      </div>
      <div>
        <div className="flex items-center justify-between gap-2 text-xs font-medium text-muted-foreground">
          Cloud SQL today
          <button
            aria-label="Refresh account overview"
            disabled={!report && !error}
            onClick={() => {
              set(undefined);
              fail(false);
              refresh(request + 1);
            }}
          >
            <RefreshCw size={14} />
          </button>
        </div>
        {report ? (
          <>
            <p className="mt-2">
              <strong className="text-xl tabular-nums">
                {report.daily_limit - report.used}
              </strong>{" "}
              of {report.daily_limit} left
            </p>
            <small>Resets at midnight UTC</small>
          </>
        ) : (
          <p role="status" className="mt-2 text-xs">
            {error
              ? "Usage unavailable. Retry or refresh the page."
              : "Loading usage…"}
          </p>
        )}
      </div>
      {report && (
        <div>
          <div className="text-xs font-medium text-muted-foreground">
            Requests · last 7 days
          </div>
          <div className="mt-2 flex gap-1">
            {days.map((d) => (
              <div
                key={d.date}
                className="min-w-0 flex-1 text-center"
                title={
                  d.date +
                  " UTC · " +
                  (d.covered ? d.total + " requests" : "No reading")
                }
              >
                <div className="flex h-8 items-end rounded-sm bg-muted">
                  <div
                    className="w-full rounded-sm bg-emerald-700"
                    style={{
                      height: d.total
                        ? Math.max(8, (d.total / peak) * 100) + "%"
                        : 0,
                    }}
                  />
                </div>
                <span className="text-[11px] tabular-nums">
                  <span className="sr-only">{d.date} UTC </span>
                  {d.covered ? d.total : "–"}
                </span>
              </div>
            ))}
          </div>
        </div>
      )}
    </section>
  );
}

export default function ProjectOverview({
  owner,
  saved,
  disabled,
  read,
  browser,
  cloud,
}: {
  owner: string;
  saved: { name: string; revision: number; bytes: number; updated: string };
  disabled: boolean;
  read: () => Promise<ArrayBuffer>;
  browser: (name: string) => void;
  cloud: (name: string) => void;
}) {
  const [branch, pick] = useState("main");
  const [branches, set] = useState<Branch[]>();
  const [loading, wait] = useState(false);
  const [error, fail] = useState("");
  async function load() {
    if (branches || loading) return;
    wait(true);
    fail("");
    try {
      set(await directory(read));
    } catch (e) {
      fail(e instanceof Error ? e.message : "Could not read branches.");
    } finally {
      wait(false);
    }
  }
  return (
    <>
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="min-w-0">
          <h1 className="break-all">{saved.name}</h1>
          <small>
            Revision {saved.revision} · Saved {saved.updated} UTC
          </small>
        </div>
        <DropdownMenu
          onOpenChange={(open) => {
            if (open) void load();
          }}
        >
          <DropdownMenuTrigger
            render={
              <Button
                aria-label={"Project branch, current branch " + branch}
                variant="outline"
                className="max-w-full bg-white"
                disabled={disabled}
              />
            }
          >
            <GitBranch />
            <span className="truncate">{branch}</span>
            <ChevronsUpDown />
          </DropdownMenuTrigger>
          <DropdownMenuContent align="end" className="w-64 max-w-[90vw]">
            <div className="px-2 py-1.5 text-xs text-muted-foreground">
              {error ||
                (branches
                  ? "Open either editor on this branch"
                  : "Reading saved branches locally…")}
            </div>
            {branches?.map((b) => (
              <DropdownMenuItem key={b.name} onClick={() => pick(b.name)}>
                <GitBranch />
                <div className="min-w-0 flex-1">
                  <div className="break-all">{b.name}</div>
                  <small className="break-all">
                    {b.from ? "From " + b.from : "Original branch"} ·{" "}
                    {b.snapshots.length}{" "}
                    {b.snapshots.length === 1 ? "snapshot" : "snapshots"}
                  </small>
                </div>
                {branch === b.name && <Check />}
              </DropdownMenuItem>
            ))}
          </DropdownMenuContent>
        </DropdownMenu>
      </div>
      <section
        className="grid min-w-0 gap-4 rounded-xl bg-[#103e31] p-5 text-white sm:grid-cols-2 sm:gap-7 sm:p-6"
        aria-label="Database editors"
      >
        <div className="grid gap-2">
          <h2 className="font-medium text-emerald-100">
            <Cloud size={17} />
            Hosted editor
          </h2>
          <p className="text-sm text-emerald-50/85">
            Run SQL on the saved branch. Review changes before saving them.
          </p>
          <Button
            className="mt-2 justify-self-start bg-white text-emerald-950 hover:bg-emerald-50"
            disabled={disabled}
            onClick={() => cloud(branch)}
          >
            <Database />
            Cloud SQL
          </Button>
        </div>
        <div className="grid gap-2 border-t border-white/20 pt-4 sm:border-l sm:border-t-0 sm:pl-6 sm:pt-0">
          <h2 className="font-medium text-emerald-100">
            <Laptop size={17} />
            Browser editor
          </h2>
          <p className="text-sm text-emerald-50/85">
            Work on a local copy. Save all branches together when you’re ready.
          </p>
          <Button
            variant="outline"
            className="mt-2 justify-self-start border-white/40 bg-transparent text-white hover:bg-white/10 hover:text-white"
            disabled={disabled}
            onClick={() => browser(branch)}
          >
            Open database
          </Button>
        </div>
      </section>
      <Summary owner={owner} bytes={saved.bytes} />
    </>
  );
}
