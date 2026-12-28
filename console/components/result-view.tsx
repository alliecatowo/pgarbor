"use client";
import { useState } from "react";
import {
  Table,
  TableBody,
  TableHead,
  TableHeader,
  TableRow,
  TableCell,
} from "@/components/ui/table";
import { numeric, orderedRows, type Sort } from "@/lib/result-data";
import ResultExport from "./result-export";
import {
  ChartBar,
  Table2,
  Search,
  X,
  ArrowUpDown,
  ArrowUp,
  ArrowDown,
} from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";

export type Result = {
  columns: { name: string }[];
  rows: (string | null)[][];
  tag: string;
  total: number;
};

export default function ResultView({ result }: { result: Result }) {
  const { columns, rows } = result;
  const metrics = columns.flatMap((_, i) =>
    rows.some((row) => numeric(row[i])) &&
    rows.every((row) => row[i] === null || numeric(row[i]))
      ? [i]
      : [],
  );
  const [chart, setChart] = useState(false);
  const [metric, setMetric] = useState(metrics.at(-1) ?? 0);
  const [label, setLabel] = useState(
    columns.findIndex((_, i) => !metrics.includes(i)),
  );
  const [filter, setFilter] = useState("");
  const search = filter.trim().toLowerCase();
  const [sort, order] = useState<Sort | null>(null);
  const visible = orderedRows(rows, sort).filter(
    ({ row }) =>
      !search ||
      row.some((cell) => String(cell).toLowerCase().includes(search)),
  );
  const values = visible.map(({ row }) => Number(row[metric]));
  // Normalize first to keep the span finite even for very large exponents.
  const scale = Math.max(...values.map(Math.abs)) || 1;
  const low = Math.min(0, ...values) / scale;
  const high = Math.max(0, ...values) / scale;
  const percent = (n: number) => (100 * (n / scale - low)) / (high - low || 1);
  const zero = percent(0);
  return (
    <>
      {rows.length === 0 && (
        <ResultExport
          result={result}
          visible={[]}
          filtered={false}
          sorted={false}
        />
      )}
      {rows.length > 0 && (
        <div className="result-tools">
          {metrics.length > 0 && (
            <>
              <Button
                size="sm"
                variant={!chart ? "secondary" : "ghost"}
                aria-pressed={!chart}
                onClick={() => setChart(false)}
              >
                <Table2 />
                Table
              </Button>
              <Button
                size="sm"
                variant={chart ? "secondary" : "ghost"}
                aria-pressed={chart}
                onClick={() => setChart(true)}
              >
                <ChartBar />
                Chart
              </Button>
            </>
          )}
          <ResultExport
            result={result}
            visible={visible.map((v) => v.row)}
            filtered={!!search}
            sorted={!!sort}
          />
          <div className="relative ml-auto min-w-28 flex-1 max-w-60">
            <Search className="absolute top-2 left-2 size-4 text-muted-foreground" />
            <Input
              aria-label="Filter loaded rows"
              placeholder="Filter rows"
              className="h-8 px-8 text-xs"
              value={filter}
              onChange={(e) => setFilter(e.target.value)}
            />
            {filter && (
              <Button
                aria-label="Clear filter"
                className="absolute top-0 right-0"
                size="icon-sm"
                variant="ghost"
                onClick={() => setFilter("")}
              >
                <X />
              </Button>
            )}
          </div>
          {sort && (
            <Button
              size="sm"
              variant="ghost"
              className="max-w-full"
              onClick={() => order(null)}
            >
              <span className="truncate">
                {columns[sort.index].name} · {sort.direction}
              </span>
              <X className="shrink-0" />
              <span className="sr-only">Clear sort</span>
            </Button>
          )}
          {search && (
            <span>
              {visible.length} of {rows.length} loaded
            </span>
          )}
        </div>
      )}
      {chart && (
        <div className="result-tools">
          <label>
            Label
            <select value={label} onChange={(e) => setLabel(+e.target.value)}>
              <option value={-1}>Row number</option>
              {columns.map((c, i) => (
                <option key={i} value={i}>
                  {i + 1} · {c.name}
                </option>
              ))}
            </select>
          </label>
          <label>
            Value
            <select value={metric} onChange={(e) => setMetric(+e.target.value)}>
              {metrics.map((i) => (
                <option key={i} value={i}>
                  {i + 1} · {columns[i].name}
                </option>
              ))}
            </select>
          </label>
        </div>
      )}
      {!visible.length && search ? (
        <div className="empty">No loaded rows match your filter.</div>
      ) : chart ? (
        <ol
          className="result-chart"
          aria-label={
            columns[metric].name +
            " by " +
            (columns[label]?.name ?? "row number")
          }
        >
          {visible.map(({ row, i }) => {
            const name = label === -1 ? "#" + (i + 1) : (row[label] ?? "NULL");
            const value = row[metric];
            const end = percent(Number(value));
            return (
              <li key={i}>
                <span title={name}>{name}</span>
                <div
                  aria-hidden="true"
                  className="relative h-5 rounded bg-emerald-950/5"
                >
                  <div
                    className="absolute inset-y-0 w-px bg-slate-400"
                    style={{ left: zero + "%" }}
                  />
                  <div
                    className={end < zero ? "bg-orange-600" : "bg-emerald-600"}
                    style={{
                      position: "absolute",
                      insetBlock: 2,
                      left: Math.min(zero, end) + "%",
                      width: Math.abs(end - zero) + "%",
                      borderRadius: 3,
                    }}
                  />
                </div>
                <strong>{value ?? "NULL"}</strong>
              </li>
            );
          })}
        </ol>
      ) : (
        <Table>
          <TableHeader>
            <TableRow>
              {columns.map((c, i) => (
                <TableHead
                  key={i}
                  aria-sort={sort?.index === i ? sort.direction : "none"}
                >
                  <button
                    type="button"
                    className="inline-flex items-center gap-1 hover:underline"
                    aria-label={
                      "Sort loaded rows by " +
                      c.name +
                      " (column " +
                      (i + 1) +
                      ")"
                    }
                    onClick={() =>
                      order(
                        sort?.index !== i
                          ? { index: i, direction: "ascending" }
                          : sort.direction === "ascending"
                            ? { index: i, direction: "descending" }
                            : null,
                      )
                    }
                  >
                    {c.name}
                    {sort?.index !== i ? (
                      <ArrowUpDown size={13} />
                    ) : sort.direction === "ascending" ? (
                      <ArrowUp size={13} />
                    ) : (
                      <ArrowDown size={13} />
                    )}
                  </button>
                </TableHead>
              ))}
            </TableRow>
          </TableHeader>
          <TableBody>
            {visible.map(({ row, i }) => (
              <TableRow key={i}>
                {row.map((cell, j) => (
                  <TableCell key={j}>{cell ?? <i>NULL</i>}</TableCell>
                ))}
              </TableRow>
            ))}
          </TableBody>
        </Table>
      )}
    </>
  );
}
