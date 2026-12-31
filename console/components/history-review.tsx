// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useEffect, useState } from "react";
import { startWorker } from "@/lib/browser-engine";
import { changes, RowReview, type Inspection } from "./schema-review";
import type { Branch } from "./snapshots";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "./ui/dialog";

type Files = { current: ArrayBuffer; previous: ArrayBuffer };
type Report = { directory: Branch[]; inspection: Inspection };
type Pair = { before: Report; after: Report };

function Scope({ before, after, preview }: Pair & { preview: boolean }) {
  const names = (r: Report) => new Set(r.directory.map((b) => b.name));
  const snapshots = (r: Report) =>
    new Set(
      r.directory.flatMap((b) =>
        b.snapshots.map((s) => JSON.stringify([b.name, s.label])),
      ),
    );
  const snapshotLabel = (key: string) =>
    (JSON.parse(key) as string[]).join(" / ");
  const rows = [
    {
      label: "Branches",
      display: (key: string) => key,
      from: names(before),
      to: names(after),
    },
    {
      label: "Snapshot names",
      display: snapshotLabel,
      from: snapshots(before),
      to: snapshots(after),
    },
  ];
  return (
    <div className="grid gap-2 rounded-lg border p-3 text-xs">
      <strong className="text-sm">Whole project</strong>
      {rows.map(({ label, display, from, to }) => (
        <div key={label}>
          <span>
            {label} · {from.size} → {to.size}
          </span>
          {[...from]
            .filter((v) => !to.has(v))
            .map((v) => (
              <p key={v} className="break-all text-destructive">
                Removed · {display(v)}
              </p>
            ))}
          {[...to]
            .filter((v) => !from.has(v))
            .map((v) => (
              <p key={v} className="break-all text-emerald-700">
                {preview ? "Added" : "Restored"} · {display(v)}
              </p>
            ))}
        </div>
      ))}
      <p className="text-muted-foreground">
        Snapshot names are listed by branch. Snapshot contents are not compared.
      </p>
    </div>
  );
}

export function InspectionDiff({
  before,
  after,
}: {
  before: Inspection;
  after: Inspection;
}) {
  const diff = changes(before, after);
  return (
    <>
      <RowReview impact={after.impact} />
      <section className="min-w-0 rounded-lg border p-3 text-xs">
        <h3 className="text-sm font-semibold">
          Public schema changes · {diff.length}
        </h3>
        <p className="text-muted-foreground">
          Columns, indexes and constraints on the selected branch.
        </p>
        {diff.map((d, i) => (
          <div key={i} className="mt-2 grid gap-1 break-all border-t pt-2">
            <strong>
              {d.kind} · {d.table}.{d.name}
            </strong>
            {d.before !== null && (
              <code className="text-destructive">− {d.before}</code>
            )}
            {d.after !== null && (
              <code className="text-emerald-700">+ {d.after}</code>
            )}
          </div>
        ))}
      </section>
    </>
  );
}

export function Comparison({
  preview,
  current,
  previous,
  branch,
  select,
  children,
}: Files & {
  children?: React.ReactNode;
  preview?: {
    name: string;
    id: string;
    revision: number;
    baseline: number;
    source: number;
  };
  branch: string;
  select: (name: string) => void;
}) {
  const [pair, show] = useState<Pair>();
  const [error, fail] = useState(false);
  useEffect(() => {
    const head = new Worker("/runtime/engine.js", { type: "module" });
    const target = new Worker("/runtime/engine.js", { type: "module" });
    const channel = new MessageChannel();
    let before: Report | undefined, after: Report | undefined;
    const timeout = setTimeout(stopWithError, 30000);
    function stop() {
      clearTimeout(timeout);
      head.terminate();
      target.terminate();
    }
    function stopWithError() {
      stop();
      fail(true);
    }
    for (const [worker, image, historyPort] of [
      [head, current, channel.port1],
      [target, previous, channel.port2],
    ] as const) {
      worker.onerror = stopWithError;
      worker.onmessageerror = stopWithError;
      worker.onmessage = ({ data }) => {
        if (
          data.error ||
          !data.inspection ||
          data.active !== branch ||
          !Array.isArray(data.directory)
        )
          return stopWithError();
        if (worker === head) before = data;
        else after = data;
        if (before && after) {
          stop();
          show({ before, after });
        }
      };
      startWorker(
        worker,
        { image, branch, head: worker === head, historyPort },
        [historyPort],
      );
    }
    return stop;
  }, [current, previous, branch]);
  if (error)
    return (
      <p role="alert">
        Could not inspect this branch. Close the comparison and check both files
        before continuing.
      </p>
    );
  if (!pair) return <p role="status">Comparing both saves locally…</p>;
  const { before, after } = pair;
  const shared = before.directory.filter((b) =>
    after.directory.some((a) => a.name === b.name),
  );

  return (
    <>
      <Scope {...pair} preview={!!preview} />
      <label className="grid min-w-0 gap-1 text-xs font-medium">
        Compare a shared branch
        <select
          className="w-full min-w-0 rounded-md border bg-background p-2 text-sm"
          value={branch}
          onChange={(e) => select(e.target.value)}
        >
          {shared.map((b) => (
            <option key={b.name} value={b.name}>
              {b.name}
            </option>
          ))}
        </select>
      </label>
      <InspectionDiff before={before.inspection} after={after.inspection} />
      {preview && (
        <button
          type="button"
          className="text-sm font-medium underline"
          onClick={() => {
            const report = {
              format: "pgarbor-preview-review-v1",
              preview,
              branch,
              projectBranches: before.directory.map((b) => b.name),
              previewBranches: after.directory.map((b) => b.name),
              changes: changes(before.inspection, after.inspection),
              rowImpact: after.inspection.impact,
            };
            const a = document.createElement("a");
            a.href = URL.createObjectURL(
              new Blob([JSON.stringify(report, null, 2)], {
                type: "application/json",
              }),
            );
            a.download = "preview-review.json";
            a.click();
            setTimeout(() => URL.revokeObjectURL(a.href), 5000);
          }}
        >
          Download comparison
        </button>
      )}
      {children}
    </>
  );
}

export default function HistoryReview({
  head,
  source,
  close,
  children,
  ...files
}: Files & {
  head: number;
  source: number | null;
  children?: React.ReactNode;
  close: () => void;
}) {
  const [branch, select] = useState("main");
  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open) close();
      }}
    >
      <DialogContent className="max-h-[85dvh] overflow-y-auto sm:max-w-xl">
        <DialogHeader>
          <DialogTitle>Preview restore</DialogTitle>
          <DialogDescription>
            Current revision {head} →{" "}
            {source === null ? "local backup" : "saved revision " + source}.
            Restore replaces every branch. This preview runs locally and leaves
            the project unchanged.
          </DialogDescription>
        </DialogHeader>
        <Comparison
          key={branch}
          branch={branch}
          select={select}
          current={files.current}
          previous={files.previous}
        >
          {children}
        </Comparison>
      </DialogContent>
    </Dialog>
  );
}
