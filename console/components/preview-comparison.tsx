// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState, useEffect } from "react";
import { GitCompare } from "lucide-react";
import type { Preview } from "./cloud-previews";
import { Comparison } from "./history-review";
import { Button } from "./ui/button";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
} from "./ui/dialog";

type Props = {
  item: Preview;
  label: string;
  owner: string;
  head: number;
  saves: { revision: number }[];
  disabled: boolean;
};

export function PreviewComparison(props: Props) {
  const [baseline, select] = useState<number>();
  const source = props.item.source_revision;
  const revisions = [props.head, ...props.saves.map((s) => s.revision)];
  const retained = revisions.includes(source);
  return (
    <>
      <Button
        variant="outline"
        size="sm"
        disabled={props.disabled}
        onClick={() => select(retained ? source : props.head)}
      >
        <GitCompare />
        Compare with project
      </Button>
      {baseline !== undefined && (
        <Dialog
          open
          onOpenChange={(open) => {
            if (!open) select(undefined);
          }}
        >
          <DialogContent className="max-h-[85dvh] overflow-y-auto sm:max-w-xl">
            <DialogHeader>
              <DialogTitle>Compare with project</DialogTitle>
              <DialogDescription className="break-words">
                Project revision {baseline} → {props.label} revision{" "}
                {props.item.revision}. Saved copies only. This review runs
                locally and leaves both databases unchanged.
              </DialogDescription>
            </DialogHeader>
            {!retained && (
              <p className="text-sm">
                {source === 0
                  ? "Uploaded backup with no project source."
                  : "Original save " +
                    source +
                    " is no longer in history."}{" "}
                Differences may include unrelated project changes.
              </p>
            )}
            <label className="grid gap-1 text-xs font-medium min-w-0">
              Project baseline
              <select
                className="w-full rounded-md border p-2 text-sm"
                value={baseline}
                onChange={(e) => select(Number(e.target.value))}
              >
                {revisions.map((n) => (
                  <option key={n} value={n}>
                    Revision {n}
                    {n === props.head ? " · Current" : ""}
                    {n === source ? " · Original" : ""}
                  </option>
                ))}
              </select>
            </label>
            <Review key={baseline} {...props} baseline={baseline} />
            <p className="text-xs text-muted-foreground">
              Reports include branch names and definitions that may contain
              sensitive values. Refresh Projects for newer saves.
            </p>
          </DialogContent>
        </Dialog>
      )}
    </>
  );
}

function Review({
  owner,
  item,
  head,
  baseline,
  label,
}: Props & { baseline: number }) {
  const [files, set] = useState<{
    current: ArrayBuffer;
    previous: ArrayBuffer;
  }>();
  const [error, fail] = useState(false);
  const [branch, select] = useState("main");
  const { id, revision } = item;
  useEffect(() => {
    const abort = new AbortController();
    async function read(path: string, expected: number, project: boolean) {
      const response = await fetch("/api/free/" + path, {
        cache: "no-store",
        signal: AbortSignal.any([abort.signal, AbortSignal.timeout(20000)]),
        headers: {
          "x-workspace-owner": owner,
          "x-revision": String(project ? head : revision),
        },
      });
      if (
        !response.ok ||
        (project && response.headers.get("x-revision") !== String(expected))
      )
        throw Error();
      return response.arrayBuffer();
    }
    Promise.all([
      read(
        baseline === head
          ? "workspace"
          : "workspace/history?revision=" + baseline,
        baseline,
        true,
      ),
      read("previews?id=" + encodeURIComponent(id), revision, false),
    ])
      .then(([current, previous]) => {
        if (!abort.signal.aborted) set({ current, previous });
      })
      .catch(() => {
        if (!abort.signal.aborted) {
          fail(true);
          abort.abort();
        }
      });
    return () => abort.abort();
  }, [owner, id, revision, head, baseline]);
  if (error)
    return (
      <p role="alert">
        Could not load both revisions. A save may have changed or expired.
        Refresh Projects and try again.
      </p>
    );
  if (!files) return <p role="status">Loading saved copies…</p>;
  return (
    <Comparison
      key={branch}
      {...files}
      branch={branch}
      select={select}
      preview={{
        name: label,
        id,
        revision,
        baseline,
        source: item.source_revision,
      }}
    />
  );
}
