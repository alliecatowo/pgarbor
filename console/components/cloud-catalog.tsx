// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { ChevronRight, Database, Table2, Search } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

export type Catalog = {
  branch: string;
  entries: [string, string, string, string][];
  limited: boolean;
};
export function completions(catalog?: Catalog) {
  const names: Record<string, string[]> = Object.create(null);
  for (const [table, column] of catalog?.entries ?? []) {
    // CodeMirror wraps complex names without escaping embedded quotes.
    // Only suggest plain identifiers. The explorer quotes all names itself.
    const plain = /^[a-z_][a-z0-9_]*$/;
    if (!plain.test(table)) continue;
    const fields = (names[table] ??= []);
    if (plain.test(column)) fields.push(column);
  }
  return names;
}

export default function CloudCatalog({
  catalog,
  branch,
  busy,
  load,
  preview,
}: {
  catalog?: Catalog;
  branch: string;
  busy: boolean;
  load: () => void;
  preview: (sql: string) => void;
}) {
  const [filter, search] = useState("");
  const [expanded, toggle] = useState<string[]>([]);
  const term = filter.trim().toLowerCase();
  const tables = new Map<string, Catalog["entries"]>();
  for (const row of catalog?.entries ?? []) {
    const [table, column] = row;
    if (
      !table.toLowerCase().includes(term) &&
      !column.toLowerCase().includes(term)
    )
      continue;
    if (!tables.has(table)) tables.set(table, []);
    tables.get(table)!.push(row);
  }
  return (
    <aside
      aria-label="Public schema"
      className="min-w-0 self-start rounded-xl border bg-white p-3 shadow-sm"
    >
      <div className="flex items-center gap-2 text-sm font-semibold">
        <Database size={16} />
        Public schema
        {catalog && (
          <span className="ml-auto text-xs font-normal text-muted-foreground">
            {tables.size} tables
          </span>
        )}
      </div>
      <div className="mt-1 break-all text-xs text-muted-foreground">
        {branch}
      </div>
      {!catalog ? (
        <div className="mt-3 grid gap-2">
          <Button size="sm" variant="outline" disabled={busy} onClick={load}>
            Load schema
          </Button>
          <small>Uses one request for this branch.</small>
        </div>
      ) : !catalog.entries.length ? (
        <p className="mt-3 text-xs">No public columns found.</p>
      ) : (
        <>
          <div className="relative mt-3">
            <Search
              size={14}
              className="absolute left-2 top-2.5 text-muted-foreground"
            />
            <Input
              aria-label="Search tables and columns"
              placeholder="Find table or column"
              className="pl-7 h-8 text-xs"
              value={filter}
              onChange={(e) => {
                search(e.target.value);
                toggle([]);
              }}
            />
          </div>
          {catalog.limited && (
            <p className="mt-2 text-xs">Showing the first 512 columns.</p>
          )}
          <div className="mt-2 max-h-56 overflow-auto lg:max-h-[55vh]">
            {!tables.size && <p className="text-xs">No matching names.</p>}
            {[...tables].map(([table, columns]) => {
              const open = term
                ? !expanded.includes(table)
                : expanded.includes(table);
              return (
                <div key={table} className="border-b last:border-0">
                  <button
                    type="button"
                    className="flex w-full min-w-0 items-center gap-1.5 rounded-md p-2 text-left hover:bg-muted text-sm"
                    aria-expanded={open}
                    aria-label={"Columns of " + table}
                    onClick={() => {
                      toggle(
                        expanded.includes(table)
                          ? expanded.filter((t) => t !== table)
                          : [...expanded, table],
                      );
                    }}
                  >
                    <ChevronRight
                      size={13}
                      className={open ? "rotate-90 shrink-0" : "shrink-0"}
                    />
                    <Table2 size={14} className="shrink-0 text-emerald-700" />
                    <span className="break-all font-mono">{table}</span>
                  </button>
                  {open && (
                    <div className="pb-2 pl-3 text-xs">
                      {columns.map(([, col, type, nullable]) => (
                        <div
                          className="flex flex-wrap justify-between gap-1 py-1"
                          key={col}
                        >
                          <code className="break-all">{col}</code>
                          <span className="break-all text-muted-foreground">
                            {type}
                            {nullable === "NO" ? " · required" : ""}
                          </span>
                        </div>
                      ))}
                      <Button
                        disabled={busy}
                        size="sm"
                        variant="outline"
                        className="mt-2 w-full"
                        aria-label={"Preview rows from " + table}
                        onClick={() =>
                          preview(
                            'SELECT * FROM public."' +
                              table.replaceAll('"', '""') +
                              '" LIMIT 25;',
                          )
                        }
                      >
                        Preview 25 rows
                      </Button>
                    </div>
                  )}
                </div>
              );
            })}
          </div>
          <p className="mt-2 text-xs text-muted-foreground">
            Row previews use one request and keep your SQL draft.
          </p>
        </>
      )}
    </aside>
  );
}
