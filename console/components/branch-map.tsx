// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { Camera, GitCompareArrows, ShieldCheck } from "lucide-react";
import type { Branch } from "./snapshots";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

// Keep ancestors of matches so filtering never makes a child look like a root.
// Walk iteratively and handle missing parents in imported files.
function layout(branches: Branch[], term: string) {
  const names = new Map(branches.map((b) => [b.name, b]));
  const children = new Map<string, Branch[]>();
  const roots: Branch[] = [];
  const visible = new Set<string>();
  for (const b of branches) {
    if (!b.from || !names.has(b.from)) roots.push(b);
    else {
      const group = children.get(b.from) ?? [];
      group.push(b);
      children.set(b.from, group);
    }
    if (
      b.name.toLowerCase().includes(term) ||
      b.snapshots.some((s) => s.label.toLowerCase().includes(term))
    ) {
      let node: Branch | undefined = b;
      while (node && !visible.has(node.name)) {
        visible.add(node.name);
        node = names.get(node.from);
      }
    }
  }
  const rows: { branch: Branch; depth: number; lines: number[] }[] = [];
  const seen = new Set<string>();
  for (const root of [...roots, ...branches]) {
    if (seen.has(root.name) || !visible.has(root.name)) continue;
    const stack = [{ branch: root, depth: 0, lines: [] as number[] }];
    while (stack.length) {
      const row = stack.pop();
      if (!row || seen.has(row.branch.name)) continue;
      seen.add(row.branch.name);
      rows.push(row);
      const group = (children.get(row.branch.name) ?? []).filter((b) =>
        visible.has(b.name),
      );
      for (let i = group.length - 1; i >= 0; i--) {
        const lines = row.lines.slice();
        if (i < group.length - 1 && row.depth < 4) lines.push(row.depth);
        stack.push({ branch: group[i], depth: row.depth + 1, lines });
      }
    }
  }
  return rows;
}

export function BranchMap({
  branches,
  active,
  disabled,
  choose,
  compare,
  protectedNames = [],
}: {
  branches: Branch[];
  active: string;
  disabled: boolean;
  choose: (name: string) => void;
  compare?: (name: string) => void;
  protectedNames?: string[];
}) {
  const [query, search] = useState("");
  const term = query.trim().toLowerCase();
  const rows = layout(branches, term);
  const count = branches.reduce((n, b) => n + b.snapshots.length, 0);
  return (
    <section className="panel min-w-0 bg-white" aria-label="Branch tree">
      <div className="flex flex-wrap items-center justify-between gap-3 border-b p-4">
        <div className="min-w-0">
          <strong className="break-all">On {active}</strong>
          <p className="text-xs text-muted-foreground">
            {branches.length} {branches.length === 1 ? "branch" : "branches"} ·{" "}
            {count} {count === 1 ? "snapshot" : "snapshots"}
          </p>
        </div>
        <Input
          type="search"
          placeholder="Find branch or snapshot"
          aria-label="Find branch or snapshot"
          className="min-w-0 sm:max-w-60"
          value={query}
          onChange={(e) => search(e.target.value)}
        />
      </div>
      {!rows.length && (
        <p className="p-4 text-sm" role="status">
          No matches.{" "}
          <button className="underline" onClick={() => search("")}>
            Clear search
          </button>
        </p>
      )}
      {rows.map(({ branch: b, depth, lines }, index) => {
        const current = b.name === active;
        const indent = Math.min(depth, 4);
        const nested = rows[index + 1]?.depth > depth;
        return (
          <div
            className={
              "record relative flex-wrap " + (current ? "bg-emerald-50" : "")
            }
            key={b.name}
            aria-current={current ? "true" : undefined}
          >
            <div
              className="absolute inset-y-0 left-3 pointer-events-none text-emerald-600"
              aria-hidden="true"
            >
              {lines.map((l) => (
                <div
                  key={l}
                  className="absolute inset-y-0 border-l border-emerald-300"
                  style={{ left: 6 + l * 14 }}
                />
              ))}
              {indent > 0 && (
                <div
                  className="absolute top-0 h-1/2 w-3.5 rounded-bl-lg border-b border-l border-emerald-300"
                  style={{ left: 6 + (indent - 1) * 14 }}
                />
              )}
              {nested && (
                <div
                  className="absolute bottom-0 h-1/2 border-l border-emerald-300"
                  style={{ left: 6 + indent * 14 }}
                />
              )}
              <div
                className={
                  "absolute top-1/2 -translate-y-1/2 size-3 rounded-full border-2 border-current " +
                  (current
                    ? "bg-emerald-600 ring-4 ring-emerald-100"
                    : "bg-white")
                }
                style={{ left: 1 + indent * 14 }}
              />
            </div>
            <div
              className="min-w-0 flex-1 basis-36 break-all"
              style={{ paddingLeft: 16 + indent * 14 }}
            >
              <div className="flex flex-wrap items-center gap-2 text-sm font-semibold">
                <span className="min-w-0">{b.name}</span>
                {current && (
                  <span className="text-xs text-emerald-800">Current</span>
                )}
                {protectedNames.includes(b.name) && (
                  <span className="inline-flex items-center gap-1 text-xs">
                    <ShieldCheck />
                    Protected
                  </span>
                )}
              </div>
              <div className="text-xs text-muted-foreground">
                {b.from
                  ? "From " + b.from
                  : b.name === "main"
                    ? "Original branch"
                    : "No visible parent"}
              </div>
              {b.snapshots
                .filter((s) => !term || s.label.toLowerCase().includes(term))
                .map((s) => (
                  <span
                    key={s.label}
                    className="mt-1 mr-2 inline-flex max-w-full gap-1 rounded bg-slate-100 p-1 text-xs"
                  >
                    <Camera />
                    <span className="min-w-0">{s.label}</span>
                  </span>
                ))}
            </div>
            {!current && (
              <div className="ml-auto flex flex-wrap gap-2">
                {compare && (
                  <Button
                    size="sm"
                    variant="ghost"
                    disabled={disabled}
                    aria-label={"Compare with " + b.name}
                    onClick={() => compare(b.name)}
                  >
                    <GitCompareArrows />
                    Compare
                  </Button>
                )}
                <Button
                  size="sm"
                  variant="outline"
                  disabled={disabled}
                  aria-label={"Switch to " + b.name}
                  onClick={() => choose(b.name)}
                >
                  Switch
                </Button>
              </div>
            )}
          </div>
        );
      })}
    </section>
  );
}
