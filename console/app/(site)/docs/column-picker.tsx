// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useRef, useState } from "react";
import { Snippet } from "../interactions";

type Column = { name: string; type: string | null; key: boolean };
type Table = { table: string; columns: Column[] };
function valid(value: unknown): value is string {
  return (
    typeof value === "string" && /^[a-zA-Z_][a-zA-Z0-9_]{0,62}$/.test(value)
  );
}
function parse(text: string): Table[] {
  const data = JSON.parse(text);
  if (!Array.isArray(data) || !data.length || data.length > 8) throw Error();
  const tables = new Set<string>();
  for (const item of data) {
    if (
      !valid(item?.table) ||
      tables.has(item.table) ||
      !Array.isArray(item.columns) ||
      !item.columns.length
    )
      throw Error();
    tables.add(item.table);
    const names = new Set<string>();
    for (const col of item.columns) {
      if (
        !valid(col?.name) ||
        names.has(col.name) ||
        typeof col.key !== "boolean" ||
        ![null, "bigint", "smallint", "integer", "boolean", "text"].includes(
          col.type,
        )
      )
        throw Error();
      names.add(col.name);
    }
  }
  return data;
}
export default function ColumnPicker({
  plan,
}: {
  plan?: { command: string; tables: string[] };
}) {
  const [data, set] = useState<Table[]>([]);
  const [chosen, select] = useState<Set<string>>(new Set());
  const [error, fail] = useState(false);
  const request = useRef(0);
  async function open(file?: File) {
    const id = ++request.current;
    set([]);
    select(new Set());
    fail(false);
    if (!file) return;
    try {
      if (file.size > 131072) throw Error();
      const tables = parse(await file.text());
      if (
        plan &&
        (tables.length !== plan.tables.length ||
          tables.some((t) => !plan.tables.includes(t.table)))
      )
        throw Error();
      if (id === request.current) set(tables);
    } catch {
      if (id === request.current) fail(true);
    }
  }
  const selected = data.map(({ table, columns }) =>
    columns.filter((c) => c.key || chosen.has(table + "." + c.name)),
  );
  const ready = selected.every(
    (list) => list.length > 0 && list.length <= 32 && list.every((c) => c.type),
  );
  const flags = data
    .map(
      ({ table }, i) =>
        "--columns " + table + "=" + selected[i].map((c) => c.name).join(","),
    )
    .join(" ");
  return (
    <section
      className="my-6 grid min-w-0 grid-cols-1 gap-3 rounded-xl border p-4 text-sm"
      aria-label="Choose snapshot columns"
    >
      <strong>Build your column list</strong>
      <label className="grid min-w-0 gap-2">
        Open columns.json in this tab
        <input
          className="min-w-0 w-full text-sm file:mr-2 file:rounded-lg file:border file:p-2"
          type="file"
          accept=".json"
          onChange={(e) => void open(e.target.files?.[0])}
        />
      </label>
      <span>
        Only open metadata from the command above. It stays in this tab. Primary
        keys are required. Other columns start unchecked.
      </span>
      {error && (
        <span role="alert">
          Choose a valid column list up to 128 KiB with simple SQL names
          {plan ? " matching the selected tables" : ""}.
        </span>
      )}
      {data.length > 0 && (
        <>
          {data.map(({ table, columns }, i) => (
            <fieldset key={table} className="min-w-0 rounded-lg border p-3">
              <legend className="break-all px-1 font-medium">
                {table} · {selected[i].length} of {columns.length}
              </legend>
              <div className="grid max-h-60 gap-2 overflow-auto">
                {columns.map((c) => {
                  const id = table + "." + c.name;
                  return (
                    <label key={id} className="flex min-w-0 items-center gap-2">
                      <input
                        type="checkbox"
                        className="accent-emerald-800"
                        aria-label={id}
                        checked={c.key || chosen.has(id)}
                        disabled={c.key || !c.type}
                        onChange={(e) => {
                          const next = new Set(chosen);
                          if (e.target.checked) next.add(id);
                          else next.delete(id);
                          select(next);
                        }}
                      />
                      <span className="min-w-0 break-all">{c.name}</span>
                      <small className="ml-auto">
                        {c.type ?? "Unsupported"}
                        {c.key ? " · Key" : ""}
                      </small>
                    </label>
                  );
                })}
              </div>
            </fieldset>
          ))}
          {ready && plan ? (
            <div className="min-w-0">
              <strong>3. Verify the selection</strong>
              <p>
                Inspect the proposed schema and row counts. Check that every
                selected column, including keys, is safe to copy.
              </p>
              <Snippet language="sh" text={plan.command + " " + flags} />
              <p>
                When ready, create a verified snapshot. Choose a new filename if
                target/snapshot.pga already exists.
              </p>
              <Snippet
                language="sh"
                text={
                  plan.command + " " + flags + " --output target/snapshot.pga"
                }
              />
            </div>
          ) : ready ? (
            <div>
              Append these options to the import command for the same tables.
              Review the printed schema before adding an output path.
              <Snippet text={flags} />
            </div>
          ) : (
            <span role="status">
              Choose 1–32 supported columns per table. If a key is unsupported,
              leave that table out and regenerate the file.
            </span>
          )}
          <button
            type="button"
            className="justify-self-start underline"
            onClick={() => select(new Set())}
          >
            Reset to primary keys
          </button>
        </>
      )}
    </section>
  );
}
