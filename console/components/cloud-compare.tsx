// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { GitCompareArrows } from "lucide-react";
import { columns, compareRows } from "@/lib/branch-compare";
import type { Branch } from "./snapshots";
import type { Result } from "./result-view";
import type { Catalog } from "./cloud-catalog";
import { Button } from "./ui/button";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
} from "./ui/dialog";

function Differences({
  before,
  after,
  schema,
}: {
  before: Result;
  after: Result;
  schema: boolean;
}) {
  const [key, choose] = useState(-1);
  let diff;
  let error;
  try {
    diff = compareRows(before, after, schema ? [0, 1] : key < 0 ? [] : [key]);
  } catch (e) {
    error = (e as Error).message;
  }
  const rows = diff && [
    ...diff.changed.flatMap(([a, b]) => [
      { label: "Before", row: a, other: b },
      { label: "After", row: b, other: a },
    ]),
    ...diff.removed.map((row) => ({ label: "Removed", row, other: null })),
    ...diff.added.map((row) => ({ label: "Added", row, other: null })),
  ];
  return (
    <>
      <p className="break-all font-mono text-xs">
        {before.tag} ({before.total}) → {after.tag} ({after.total})
      </p>
      {!schema && before.columns.length > 0 && (
        <label className="flex gap-2 items-center">
          Match by
          <select
            className="min-w-0 flex-1 rounded border p-2"
            value={key}
            onChange={(e) => choose(Number(e.target.value))}
          >
            <option value={-1}>Entire row</option>
            {before.columns.map((c, i) => (
              <option value={i} key={i}>
                {i + 1} · {c.name}
              </option>
            ))}
          </select>
        </label>
      )}
      {error && <p role="alert">{error}</p>}
      {diff && (
        <p role="status" className="flex flex-wrap gap-2 font-medium">
          <span className="text-emerald-800">{diff.added.length} added</span>
          <span className="text-rose-800">{diff.removed.length} removed</span>
          <span className="text-amber-900">{diff.changed.length} changed</span>
          <span>{diff.unchanged} unchanged</span>
        </p>
      )}
      {!!rows?.length && (
        <div className="overflow-auto max-h-[40dvh] rounded border">
          <table className="text-left text-xs w-full">
            <thead className="sticky top-0 bg-slate-100">
              <tr>
                <th className="p-2">Change</th>
                {before.columns.map((c, i) => (
                  <th className="p-2" key={i}>
                    {c.name}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {rows.map(({ label, row, other }, i) => (
                <tr
                  key={i}
                  className={
                    label === "Before" || label === "Removed"
                      ? "bg-rose-50"
                      : "bg-emerald-50"
                  }
                >
                  <th className="p-2">{label}</th>
                  {row.map((cell, j) => (
                    <td key={j} className="p-2 font-mono whitespace-pre">
                      {other && other[j] !== cell ? (
                        <mark>{JSON.stringify(cell)}</mark>
                      ) : (
                        JSON.stringify(cell)
                      )}
                    </td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </>
  );
}

export default function CloudCompare({
  active,
  branches,
  draft,
  disabled,
  query,
}: {
  active: string;
  branches: Branch[];
  draft: string;
  disabled: boolean;
  query: (
    branch: string,
    sql: string,
  ) => Promise<{ catalog?: Catalog; results?: Result[] }>;
}) {
  const choices = branches.filter((b) => b.name !== active);
  const parent = branches.find((b) => b.name === active)?.from;
  const [base, pick] = useState(
    choices.find((b) => b.name === parent)?.name ?? choices[0].name,
  );
  const [open, toggle] = useState(false);
  const [schema, mode] = useState(false);
  const [running, setRunning] = useState("");
  const [error, fail] = useState("");
  const [pair, show] = useState<[Result[], Result[]]>();
  const [index, select] = useState(0);
  function clear() {
    show(undefined);
    fail("");
    select(0);
  }
  async function compare() {
    clear();
    let current = base;
    async function read(branch: string) {
      current = branch;
      setRunning(branch);
      const data = await query(branch, schema ? "" : draft);
      if (schema) return [columns(branch, data.catalog)];
      if (!data.results?.length) throw Error("No results returned.");
      return data.results;
    }
    try {
      const before = await read(base);
      const after = await read(active);
      if (before.length !== after.length)
        throw Error("Statement counts differ. Try one query at a time.");
      show([before, after]);
    } catch (e) {
      fail(current + " · " + (e as Error).message);
    } finally {
      setRunning("");
    }
  }
  return (
    <>
      <Button
        variant="outline"
        disabled={disabled}
        onClick={() => toggle(true)}
      >
        <GitCompareArrows />
        Compare branches
      </Button>
      <Dialog
        open={open}
        onOpenChange={(value) => {
          if (!running) {
            clear();
            toggle(value);
          }
        }}
      >
        <DialogContent
          showCloseButton={!running}
          className="grid-cols-1 max-h-[90dvh] overflow-auto sm:max-w-3xl"
        >
          <DialogHeader>
            <DialogTitle>Compare branches</DialogTitle>
            <DialogDescription>
              Two Cloud SQL requests. Each runs on a temporary copy of the same
              save. Changes are discarded.
            </DialogDescription>
          </DialogHeader>
          <div className="flex items-center flex-wrap gap-2">
            <select
              aria-label="Baseline branch"
              disabled={!!running}
              value={base}
              className="max-w-full rounded border p-2"
              onChange={(e) => {
                clear();
                pick(e.target.value);
              }}
            >
              {choices.map((b) => (
                <option key={b.name}>{b.name}</option>
              ))}
            </select>
            <strong className="break-all">→ {active}</strong>
          </div>
          <div className="flex gap-1 flex-wrap">
            {["Editor SQL", "Public columns"].map((label, i) => (
              <Button
                key={label}
                disabled={!!running}
                aria-pressed={schema === !!i}
                variant={schema === !!i ? "default" : "outline"}
                onClick={() => {
                  clear();
                  mode(!!i);
                }}
              >
                {label}
              </Button>
            ))}
          </div>
          {schema ? (
            <p>
              Match public columns by table and name. Check type and
              nullability.
            </p>
          ) : (
            <>
              <pre className="rounded bg-slate-950 text-slate-100 text-xs p-3 max-h-32 overflow-auto">
                {draft || "Enter SQL in the editor first."}
              </pre>
              <p>
                Compare values as text, ignoring row order. The entire draft
                runs on each branch.
              </p>
            </>
          )}
          <Button
            disabled={!!running || (!schema && !draft.trim())}
            onClick={compare}
          >
            {running ? "Running…" : schema ? "Compare columns" : "Run on both"}
          </Button>
          {running && (
            <p role="status" className="break-all">
              Reading {running}…
            </p>
          )}
          {error && (
            <p role="alert" className="break-all text-rose-800">
              {error}
            </p>
          )}
          {pair && (
            <>
              {pair[0].length > 1 && (
                <select
                  aria-label="Statement result"
                  className="border rounded p-2 min-w-0"
                  value={index}
                  onChange={(e) => select(Number(e.target.value))}
                >
                  {pair[0].map((r, i) => (
                    <option key={i} value={i}>
                      {i + 1} · {r.tag} → {pair[1][i].tag}
                    </option>
                  ))}
                </select>
              )}
              <Differences
                key={index}
                before={pair[0][index]}
                after={pair[1][index]}
                schema={schema}
              />
            </>
          )}
        </DialogContent>
      </Dialog>
    </>
  );
}
