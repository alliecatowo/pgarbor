// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { digest, reportOrigin, type ReviewOrigin } from "./review-origin";

import { useState } from "react";
import { Download } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import { Badge } from "./ui/badge";

type TableImpact = {
  table: string;
  before: number | null;
  after: number | null;
  removed?: number;
  added?: number;
};
type Impact = { state: "limit" } | { state: "compared"; tables: TableImpact[] };

export function RowReview({ impact }: { impact?: Impact }) {
  if (!impact || impact.state === "limit")
    return (
      <p className="text-sm text-muted-foreground">
        {impact
          ? "Row comparison skipped. A branch has more than 32 public tables."
          : "Row comparison off."}
      </p>
    );
  const changed = impact.tables.filter(
    (t) => t.before !== t.after || t.removed || t.added,
  );
  const counts = impact.tables.filter((t) => t.removed === undefined);
  const loss = changed.some(
    (t) => t.after === null || (t.before !== null && t.after < t.before),
  );
  const visible = [...changed, ...counts.filter((t) => t.before === t.after)];
  return (
    <section
      className="rounded-lg border p-3 space-y-2 text-xs"
      aria-label="Row comparison"
    >
      <div className="flex flex-wrap gap-2 items-center justify-between">
        <h4 className="font-semibold text-sm">
          Row changes · {changed.length} of {impact.tables.length} tables
        </h4>
        {loss && (
          <Badge variant="destructive">Fewer rows or dropped table</Badge>
        )}
      </div>
      {visible.map(({ table, before, after, removed, added }) => (
        <div
          key={table}
          className="flex flex-wrap items-center justify-between gap-2 border-t pt-2"
        >
          <code className="break-all font-semibold">{identifier(table)}</code>
          <div className="flex flex-wrap items-center gap-2 tabular-nums">
            <span>
              {before === null ? "New" : before} →{" "}
              {after === null ? "Dropped" : after}
            </span>
            {removed === undefined ? (
              <Badge variant="secondary">Counts only</Badge>
            ) : (
              <>
                {!!removed && (
                  <span className="text-rose-700 dark:text-rose-300">
                    −{removed} removed
                  </span>
                )}
                {!!added && (
                  <span className="text-emerald-700 dark:text-emerald-300">
                    +{added} added
                  </span>
                )}
              </>
            )}
          </div>
        </div>
      ))}
      <p className="text-muted-foreground leading-relaxed">
        Updates count as a removal and an addition. Compares displayed values in
        ordinary public tables, including duplicates.
        {counts.length > 0 &&
          " Counts only means the columns differ or the row limit was reached. Equal totals can hide edits."}
      </p>
    </section>
  );
}

export type Inspection = {
  impact?: Impact;
  version: string;
  columns: [string, string, string, string, string | null, string, string][];
  constraints: [string, string, string][];
  indexes: [string, string, string][];
};

type Definition = {
  kind: "Column" | "Index" | "Constraint";
  table: string;
  name: string;
  definition: string;
};

function definitions(snapshot: Inspection) {
  const items = new Map<string, Definition>();
  function add(item: Definition) {
    items.set(JSON.stringify([item.kind, item.table, item.name]), item);
  }
  for (const [
    table,
    name,
    type,
    required,
    expression,
    identity,
    generated,
  ] of snapshot.columns) {
    const value = identity
      ? "GENERATED " +
        (identity === "a" ? "ALWAYS" : "BY DEFAULT") +
        " AS IDENTITY"
      : generated
        ? "GENERATED ALWAYS AS (" +
          expression +
          ") " +
          (generated === "s" ? "STORED" : "VIRTUAL")
        : expression === null
          ? ""
          : "DEFAULT " + expression;
    add({
      table,
      name,
      kind: "Column",
      definition: [type, value, required === "t" ? "NOT NULL" : "NULL"]
        .filter(Boolean)
        .join(" "),
    });
  }
  for (const [table, name, definition] of snapshot.constraints)
    add({ table, name, kind: "Constraint", definition });
  for (const [table, name, definition] of snapshot.indexes)
    add({ table, name, kind: "Index", definition });
  return items;
}

export function changes(before: Inspection, after: Inspection) {
  const a = definitions(before),
    b = definitions(after);
  const diff = [];
  for (const key of new Set([...a.keys(), ...b.keys()])) {
    const left = a.get(key),
      right = b.get(key);
    if (left?.definition === right?.definition) continue;
    const { kind, table, name } = (left ?? right)!;
    diff.push({
      kind,
      table,
      name,
      before: left?.definition ?? null,
      after: right?.definition ?? null,
    });
  }
  return diff;
}

function identifier(value: string) {
  return /^[a-z_][a-z0-9_]*$/.test(value)
    ? value
    : '"' + value.replaceAll('"', '""') + '"';
}

export default function SchemaReview({
  origin,
  diff,
  impact,
  base,
  branch,
  sql,
  image,
  version,
}: {
  impact?: Impact;
  origin?: ReviewOrigin;
  diff: ReturnType<typeof changes>;
  base: string;
  branch: string;
  sql: string;
  image: ArrayBuffer;
  version: string;
}) {
  const [include, setInclude] = useState(false);
  const [query, setQuery] = useState("");
  const [kind, setKind] = useState("");
  const search = query.trim().toLowerCase();
  const visible = diff.filter(
    (item) =>
      (!kind || kind === item.kind) &&
      (!search ||
        (item.table + "." + item.name).toLowerCase().includes(search)),
  );
  const [error, setError] = useState(false);
  const [busy, setBusy] = useState(false);
  async function download() {
    setBusy(true);
    setError(false);
    try {
      const [sqlSha256, sourceImageSha256] = await Promise.all([
        digest(new TextEncoder().encode(sql).buffer),
        digest(image),
      ]);
      const report = {
        format: "pgarbor-schema-review-v1",
        compatibility: version,
        schema: "public",
        base,
        branch,
        sourceImageSha256,
        sqlSha256,
        reviewOrigin:
          include && origin ? reportOrigin(origin, sqlSha256) : undefined,
        changes: diff,
        rowImpact: impact ?? { state: "disabled" },
      };
      const a = document.createElement("a");
      a.href = URL.createObjectURL(
        new Blob([JSON.stringify(report, null, 2) + "\n"], {
          type: "application/json",
        }),
      );
      a.download = branch + "-review.json";
      a.click();
      setTimeout(() => URL.revokeObjectURL(a.href), 5000);
    } catch {
      setError(true);
    } finally {
      setBusy(false);
    }
  }
  return (
    <section className="min-w-0 space-y-3" aria-label="Schema review">
      {origin && (
        <label className="flex items-start gap-2 text-xs">
          <input
            type="checkbox"
            checked={include}
            disabled={busy}
            onChange={(e) => setInclude(e.target.checked)}
          />
          Include original review sources in JSON. This shares potentially
          private repository names, PR numbers, commits, file paths and
          checksums.
        </label>
      )}
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h3 className="font-semibold">
          Public schema · {diff.length}{" "}
          {diff.length === 1 ? "change" : "changes"}
        </h3>
        <Button
          type="button"
          variant="outline"
          size="sm"
          disabled={busy}
          onClick={download}
        >
          <Download /> Save report
        </Button>
      </div>
      {error && (
        <p role="alert">
          Could not create the report. Try an HTTPS or localhost workspace.
        </p>
      )}
      <RowReview impact={impact} />
      {diff.length === 0 && (
        <p className="text-sm">
          No column, constraint or index differences detected. Row data may
          still have changed.
        </p>
      )}
      {diff.length > 1 && (
        <>
          <div className="flex flex-wrap gap-2">
            <Input
              className="min-w-32 flex-1"
              aria-label="Filter schema changes"
              placeholder="Find object"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
            />
            <select
              aria-label="Schema object type"
              className="rounded-lg border px-2 text-sm h-9"
              value={kind}
              onChange={(e) => setKind(e.target.value)}
            >
              <option value="">All objects</option>
              <option value="Column">Columns</option>
              <option value="Constraint">Constraints</option>
              <option value="Index">Indexes</option>
            </select>
          </div>
          {(query || kind) && (
            <div className="flex items-center justify-between text-xs text-muted-foreground">
              <span role="status">
                Showing {visible.length} of {diff.length}
              </span>
              <Button
                size="sm"
                variant="ghost"
                onClick={() => {
                  setQuery("");
                  setKind("");
                }}
              >
                Clear filters
              </Button>
            </div>
          )}
        </>
      )}
      <ul className="divide-y rounded-lg border empty:hidden">
        {visible.map(({ table, kind, name, before, after }) => (
          <li
            key={JSON.stringify([table, kind, name])}
            className="grid gap-1.5 p-3"
          >
            <div className="flex flex-wrap items-center gap-2 text-xs">
              <Badge variant={!after ? "destructive" : "secondary"}>
                {!after ? "Removed" : !before ? "Added" : "Changed"}
              </Badge>
              <span className="text-muted-foreground">{kind}</span>
              <code className="break-all font-semibold">
                {identifier(table)}.{identifier(name)}
              </code>
            </div>
            {before !== null && (
              <code className="[overflow-wrap:anywhere] whitespace-pre-wrap rounded bg-rose-50 p-2 text-xs text-rose-900">
                <span className="sr-only">Before </span>− {before}
              </code>
            )}
            {after !== null && (
              <code className="[overflow-wrap:anywhere] whitespace-pre-wrap rounded bg-emerald-50 p-2 text-xs text-emerald-900">
                <span className="sr-only">After </span>+ {after}
              </code>
            )}
          </li>
        ))}
      </ul>
      <p className="text-xs leading-relaxed text-muted-foreground">
        Compares public columns, constraints and indexes. Reports include all
        changes, even when filtered. Definitions can contain sensitive literals.
        Review before sharing.
      </p>
    </section>
  );
}
