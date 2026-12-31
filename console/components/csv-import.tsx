// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useEffect, useRef, useState } from "react";
import { startWorker } from "@/lib/browser-engine";
import type { Preview } from "./migration";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
} from "./ui/dialog";

async function read(file: File) {
  if (!file.size || file.size > 262144)
    throw Error("Choose a nonempty CSV up to 256 KiB.");
  const { parse } = await import("csv-parse/browser/esm/sync");
  const buffer = await file.arrayBuffer();
  let records: string[][];
  try {
    const text = new TextDecoder("utf-8", { fatal: true }).decode(buffer);
    if (text.includes("\0")) throw Error();
    records = parse(text, { skip_empty_lines: true, to: 1002 });
  } catch {
    throw Error(
      "Check UTF-8 encoding, quotes and the number of fields in each row. Remove any NUL characters.",
    );
  }
  if (records.length < 2 || records.length > 1001)
    throw Error("Include one header and 1–1,000 data rows.");
  const [headers, ...rows] = records;
  if (headers.some((h) => new TextEncoder().encode(h).length > 256))
    throw Error("Limit each source header to 256 UTF-8 bytes.");
  if (headers.length > 32) throw Error("Use up to 32 columns.");
  const columns = headers.map((h, i) => {
    const key = h
      .trim()
      .toLowerCase()
      .replace(/[^a-z0-9]+/g, "_")
      .replace(/^_+|_+$/g, "");
    return key
      ? /^[a-z]/.test(key)
        ? key
        : "col_" + key
      : "column_" + (i + 1);
  });
  if (
    columns.some((c) => c.length > 63) ||
    new Set(columns).size !== columns.length
  )
    throw Error(
      "Use distinct column names up to 63 characters after conversion to lowercase SQL names.",
    );
  return { headers, columns, rows };
}

export default function CsvImport({
  image,
  base,
  tables,
  branches,
  cancel,
  keep,
}: {
  image: ArrayBuffer;
  base: string;
  tables: string[];
  branches: string[];
  cancel: () => void;
  keep: (worker: Worker, data: Preview, sql: string) => void;
}) {
  const [table, setTable] = useState("imported_data");
  const [branch, setBranch] = useState(() => {
    let i = 1;
    while (branches.includes("csv-" + i)) i++;
    return "csv-" + i;
  });
  const [data, setData] = useState<Awaited<ReturnType<typeof read>>>();
  const [error, fail] = useState("");
  const [reading, setReading] = useState(false);
  const [busy, setBusy] = useState(false);
  const pending = useRef<Worker | null>(null);
  const timer = useRef<number | undefined>(undefined);
  const selection = useRef(0);
  function stop() {
    clearTimeout(timer.current);
    pending.current?.terminate();
    pending.current = null;
  }
  useEffect(() => stop, []);
  async function choose(file?: File) {
    const id = ++selection.current;
    setData(undefined);
    fail("");
    setReading(!!file);
    if (!file) return;
    try {
      const parsed = await read(file);
      if (id === selection.current) setData(parsed);
    } catch (e) {
      if (id === selection.current)
        fail(e instanceof Error ? e.message : "Could not read file.");
    } finally {
      if (id === selection.current) setReading(false);
    }
  }
  function run() {
    if (!data || busy || pending.current) return;
    if (tables.includes(table))
      return fail("That table already exists. Choose a new name.");
    if (branches.includes(branch))
      return fail("That branch already exists. Choose a new name.");
    fail("");
    setBusy(true);
    try {
      const w = new Worker("/runtime/engine.js", { type: "module" });
      pending.current = w;
      function reject(message: string) {
        if (pending.current !== w) return;
        stop();
        setBusy(false);
        fail(message + " Your workspace is unchanged.");
      }
      w.onerror = () => reject("The import engine stopped.");
      timer.current = window.setTimeout(
        () => reject("Import timed out."),
        30000,
      );
      w.onmessage = ({ data: d }) => {
        if (pending.current !== w) return;
        if (
          d.error ||
          d.active !== branch ||
          d.imported !== data.rows.length ||
          !d.sql
        )
          return reject(d.error || "Could not verify the new branch.");
        clearTimeout(timer.current);
        pending.current = null;
        keep(w, d, d.sql);
      };
      startWorker(w, {
        image,
        branch: base,
        csv: { table, branch, columns: data.columns, rows: data.rows },
      });
    } catch {
      stop();
      setBusy(false);
      fail("Could not start the import engine.");
    }
  }
  function close() {
    stop();
    cancel();
  }
  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open) close();
      }}
    >
      <DialogContent className="max-h-[90dvh] grid-cols-[minmax(0,1fr)] overflow-y-auto sm:max-w-2xl">
        <DialogHeader>
          <DialogTitle>Import CSV</DialogTitle>
          <DialogDescription>
            Preview your file locally. Create a text table on a new branch of{" "}
            <b className="break-all">{base}</b>. Saving a copy later includes
            every branch.
          </DialogDescription>
        </DialogHeader>
        <form
          className="grid min-w-0 gap-4 text-sm"
          onSubmit={(e) => {
            e.preventDefault();
            run();
          }}
        >
          <label className="grid min-w-0 gap-2">
            CSV file
            <Input
              type="file"
              disabled={busy}
              accept=".csv,text/csv"
              onChange={(e) => void choose(e.target.files?.[0])}
            />
          </label>
          <p className="text-xs text-muted-foreground">
            UTF-8 with a header · 256 KiB · 1,000 rows · 32 columns. Empty
            fields stay empty strings.
          </p>
          {reading && <p role="status">Reading CSV…</p>}
          {data && (
            <>
              <div className="grid gap-2 sm:grid-cols-2">
                <label>
                  New table
                  <Input
                    required
                    disabled={busy}
                    value={table}
                    maxLength={63}
                    pattern="[a-z][a-z0-9_]*"
                    title="Start with a lowercase letter. Use lowercase letters, digits and underscores."
                    onChange={(e) => {
                      setTable(e.target.value);
                      fail("");
                    }}
                  />
                </label>
                <label>
                  New branch
                  <Input
                    required
                    disabled={busy}
                    value={branch}
                    maxLength={32}
                    pattern="[a-zA-Z0-9_][a-zA-Z0-9_.\-]*"
                    onChange={(e) => {
                      setBranch(e.target.value);
                      fail("");
                    }}
                  />
                </label>
              </div>
              <strong>
                {data.rows.length.toLocaleString()} rows · {data.columns.length}{" "}
                columns
              </strong>
              <div className="min-w-0 overflow-auto rounded-lg border">
                <table className="w-full text-left text-xs">
                  <thead className="bg-muted">
                    <tr>
                      {data.columns.map((name, i) => (
                        <th key={name} className="p-2 align-bottom">
                          <div className="max-w-60 truncate font-normal">
                            {data.headers[i]}
                          </div>
                          <code>{name}</code>
                        </th>
                      ))}
                    </tr>
                  </thead>
                  <tbody>
                    {data.rows.slice(0, 5).map((row, i) => (
                      <tr key={i} className="border-t">
                        {row.map((cell, j) => (
                          <td key={j} className="max-w-60 truncate p-2">
                            {cell}
                          </td>
                        ))}
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
              <p className="text-xs text-muted-foreground">
                First {Math.min(5, data.rows.length)} rows. SQL names appear
                below the original headers. Your previous editor text stays in
                Activity.
              </p>
            </>
          )}
          {error && (
            <p className="break-words text-red-700" role="alert">
              {error}
            </p>
          )}
          <div className="flex flex-wrap justify-end gap-2">
            <Button type="button" variant="outline" onClick={close}>
              Cancel
            </Button>
            <Button type="submit" disabled={!data || busy}>
              {busy ? "Importing…" : "Import on new branch"}
            </Button>
          </div>
        </form>
      </DialogContent>
    </Dialog>
  );
}
