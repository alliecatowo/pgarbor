// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";

import { useState } from "react";
import { Download } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
import { Badge } from "./ui/badge";

export type Inspection = {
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

async function digest(input: ArrayBuffer) {
  const bytes = await crypto.subtle.digest("SHA-256", input);
  return Array.from(new Uint8Array(bytes), (v) =>
    v.toString(16).padStart(2, "0"),
  ).join("");
}

function identifier(value: string) {
  return /^[a-z_][a-z0-9_]*$/.test(value)
    ? value
    : '"' + value.replaceAll('"', '""') + '"';
}

export default function SchemaReview({
  diff,
  base,
  branch,
  sql,
  image,
  version,
}: {
  diff: ReturnType<typeof changes>;
  base: string;
  branch: string;
  sql: string;
  image: ArrayBuffer;
  version: string;
}) {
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
        changes: diff,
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
