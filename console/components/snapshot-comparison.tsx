// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useEffect, useState } from "react";
import { startWorker } from "@/lib/browser-engine";
import { InspectionDiff } from "./history-review";
import type { Inspection } from "./schema-review";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
} from "./ui/dialog";
type Pair = { before: Inspection; after: Inspection };
export default function SnapshotComparison({
  owner,
  revision,
  point,
  close,
}: {
  owner: string;
  revision: number;
  point: { branch: string; label: string; sequence: string };
  close: () => void;
}) {
  const [pair, setPair] = useState<Pair>();
  const [error, fail] = useState("");
  useEffect(() => {
    const controller = new AbortController();
    let worker: Worker | undefined;
    const unavailable =
      "Comparison unavailable. Reopen Cloud SQL or restore as a separate branch to inspect the snapshot.";
    const timer = setTimeout(() => stop(unavailable), 45000);
    function stop(message?: string) {
      if (controller.signal.aborted) return;
      controller.abort();
      clearTimeout(timer);
      worker?.terminate();
      if (message) fail(message);
    }
    async function inspect() {
      const response = await fetch("/api/free/workspace", {
        cache: "no-store",
        signal: controller.signal,
        headers: { "x-workspace-owner": owner, "x-revision": String(revision) },
      });
      if (
        response.status === 409 ||
        (response.ok && response.headers.get("x-revision") !== String(revision))
      )
        return stop(
          "Project changed. Reopen Cloud SQL to compare the latest revision.",
        );
      if (!response.ok) return stop(unavailable);
      const image = await response.arrayBuffer();
      if (controller.signal.aborted) return;
      worker = new Worker("/runtime/engine.js", { type: "module" });
      worker.onerror = worker.onmessageerror = () => stop(unavailable);
      worker.onmessage = ({ data }) => {
        if (controller.signal.aborted) return;
        if (!data?.before || !data.after?.impact) return stop(unavailable);
        setPair(data);
        stop();
      };
      startWorker(
        worker,
        { image, branch: point.branch, compareSnapshot: point },
        [image],
      );
    }
    void inspect().catch(() => stop(unavailable));
    return () => stop();
  }, [owner, revision, point]);
  return (
    <Dialog
      open
      onOpenChange={(v) => {
        if (!v) close();
      }}
    >
      <DialogContent className="grid-cols-1 max-h-[85dvh] overflow-auto sm:max-w-xl">
        <DialogHeader>
          <DialogTitle>Compare snapshot</DialogTitle>
          <DialogDescription className="break-all">
            {point.branch} at revision {revision} → {point.label} at commit{" "}
            {point.sequence}
          </DialogDescription>
        </DialogHeader>
        <p className="text-sm">
          Changes from the saved branch to this snapshot. This check reads a
          copy of the project in your browser. No changes are saved.
        </p>
        {error ? (
          <p role="alert" className="text-sm text-destructive">
            {error}
          </p>
        ) : pair ? (
          <InspectionDiff {...pair} />
        ) : (
          <p role="status">Comparing public tables locally…</p>
        )}
      </DialogContent>
    </Dialog>
  );
}
