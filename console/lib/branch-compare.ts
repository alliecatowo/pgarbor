// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import type { Result } from "../components/result-view";
import type { Catalog } from "../components/cloud-catalog";

type Row = Result["rows"][number];
export function columns(branch: string, catalog?: Catalog): Result {
  if (!catalog || catalog.branch !== branch || catalog.limited)
    throw Error(
      "A complete public schema is unavailable. Query information_schema.columns with a filter.",
    );
  return {
    columns: ["Table", "Column", "Type", "Nullable"].map((name) => ({ name })),
    rows: catalog.entries,
    total: catalog.entries.length,
    tag: "Public columns",
  };
}

export function compareRows(
  before: Result,
  after: Result,
  keys: number[] = [],
) {
  if ([before, after].some((result) => result.total !== result.rows.length))
    throw Error(
      "Incomplete results. Narrow the query to 100 rows per branch or fewer.",
    );
  const names = (result: Result) => result.columns.map((c) => c.name);
  if (JSON.stringify(names(before)) !== JSON.stringify(names(after)))
    throw Error(
      "Column names or order differ. Select the same columns on both branches.",
    );
  if (!before.columns.length)
    throw Error(
      "No result columns. Include RETURNING or a SELECT to compare values.",
    );

  // A bucket per full row preserves duplicate counts. A chosen key must
  // identify exactly one row on each side where it appears.
  function index(rows: Row[]) {
    const groups = new Map<string, Row[]>();
    for (const row of rows) {
      const values = keys.length ? keys.map((i) => row[i]) : row;
      const id = JSON.stringify(values);
      const group = groups.get(id) ?? [];
      if (keys.length && (group.length || values.includes(null)))
        throw Error(
          "Choose a unique, non-null key on both branches or match entire rows.",
        );
      group.push(row);
      groups.set(id, group);
    }
    return groups;
  }

  const left = index(before.rows);
  const right = index(after.rows);
  const changed: [Row, Row][] = [];
  const removed: Row[] = [];
  let unchanged = 0;
  for (const [id, rows] of left) {
    for (const row of rows) {
      const match = right.get(id)?.pop();
      if (!match) removed.push(row);
      else if (JSON.stringify(row) !== JSON.stringify(match))
        changed.push([row, match]);
      else unchanged++;
    }
  }
  return {
    changed,
    removed,
    added: Array.from(right.values()).flat(),
    unchanged,
  };
}
