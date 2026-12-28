// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { Download } from "lucide-react";
import { exportRows } from "@/lib/result-data";
import type { Result } from "./result-view";
import { Button } from "./ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogTitle,
  DialogHeader,
} from "./ui/dialog";

export default function ResultExport({
  result,
  visible,
  filtered,
  sorted,
}: {
  result: Result;
  visible: Result["rows"];
  filtered: boolean;
  sorted: boolean;
}) {
  const [open, toggle] = useState(false);
  const [original, all] = useState(false);
  const [omit, exclude] = useState<number[]>([]);
  const indices = result.columns
    .map((_, i) => i)
    .filter((i) => !omit.includes(i));
  const source = original ? result.rows : visible;
  const partial = result.total > result.rows.length;
  function download(format: "csv" | "json") {
    const link = document.createElement("a");
    link.href = URL.createObjectURL(
      new Blob([exportRows(result, source, indices, format)], {
        type: format === "json" ? "application/json" : "text/csv;charset=utf-8",
      }),
    );
    link.download =
      "pgarbor-results" +
      (partial ? "-partial" : "") +
      (source.length !== result.rows.length ? "-filtered" : "") +
      "." +
      format;
    link.click();
    setTimeout(() => URL.revokeObjectURL(link.href), 30000);
  }
  return (
    <>
      <Button
        size="sm"
        variant="ghost"
        onClick={() => {
          all(false);
          toggle(true);
        }}
      >
        <Download />
        Export rows
      </Button>
      <Dialog open={open} onOpenChange={toggle}>
        <DialogContent className="grid-cols-1 max-h-[90dvh] overflow-y-auto sm:max-w-lg">
          <DialogHeader>
            <DialogTitle>Export rows</DialogTitle>
            <DialogDescription>
              Choose which data to download from this statement. Files are
              created in this tab without rerunning SQL.
            </DialogDescription>
          </DialogHeader>
          {partial && (
            <p className="rounded bg-amber-50 text-amber-950 p-3">
              Partial result. Only {result.rows.length} of {result.total} rows
              loaded. Narrow the query to export a complete result.
            </p>
          )}
          {(filtered || sorted) && (
            <fieldset className="grid gap-2">
              <legend className="font-medium mb-1">Rows</legend>
              <label className="flex gap-2 items-center">
                <input
                  type="radio"
                  name="scope"
                  checked={!original}
                  onChange={() => all(false)}
                />
                Current view ({visible.length})
              </label>
              <label className="flex gap-2 items-center">
                <input
                  type="radio"
                  name="scope"
                  checked={original}
                  onChange={() => all(true)}
                />
                All loaded in original order ({result.rows.length})
              </label>
            </fieldset>
          )}
          <fieldset className="grid min-w-0 grid-cols-1 gap-1">
            <legend className="font-medium">Columns</legend>
            <div className="flex gap-2">
              <Button variant="ghost" size="sm" onClick={() => exclude([])}>
                Select all
              </Button>
              <Button
                variant="ghost"
                size="sm"
                onClick={() => exclude(result.columns.map((_, i) => i))}
              >
                Clear columns
              </Button>
            </div>
            <div className="grid gap-2 max-h-40 overflow-y-auto rounded border p-2">
              {result.columns.map((c, i) => (
                <label key={i} className="flex items-center gap-2 break-all">
                  <input
                    type="checkbox"
                    checked={!omit.includes(i)}
                    onChange={(e) =>
                      exclude(
                        e.target.checked
                          ? omit.filter((n) => n !== i)
                          : [...omit, i],
                      )
                    }
                  />
                  {i + 1} · {c.name}
                </label>
              ))}
            </div>
          </fieldset>
          <p role="status" className="font-medium">
            {source.length} {source.length === 1 ? "row" : "rows"} ×{" "}
            {indices.length} {indices.length === 1 ? "column" : "columns"}
          </p>
          <small>
            JSON preserves nulls and duplicate names. CSV leaves nulls blank and
            prefixes formula-like text with an apostrophe. Import untrusted CSV
            as text.
          </small>
          <div className="flex flex-wrap gap-2">
            {(["json", "csv"] as const).map((format) => (
              <Button
                key={format}
                disabled={
                  !indices.length || (!source.length && result.rows.length > 0)
                }
                variant={format === "json" ? "default" : "outline"}
                onClick={() => download(format)}
              >
                Download {format.toUpperCase()}
              </Button>
            ))}
          </div>
        </DialogContent>
      </Dialog>
    </>
  );
}
