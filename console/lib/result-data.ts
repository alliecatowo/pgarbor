// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import type { Result } from "../components/result-view";

type Row = Result["rows"][number];
export type Sort = { index: number; direction: "ascending" | "descending" };
const decimal = /^[+-]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?$/i;
export function numeric(value: string | null) {
  return (
    value !== null && decimal.test(value) && Number.isFinite(Number(value))
  );
}

// Compare decimal strings without rounding BIGINTs or fractional digits to floats.
function parts(value: string) {
  const [number, exponent = "0"] = value
    .replace(/^[+-]/, "")
    .toLowerCase()
    .split("e");
  const [whole, fraction = ""] = number.split(".");
  const digits = whole + fraction;
  const start = digits.search(/[1-9]/);
  let end = digits.length;
  while (end > 0 && digits[end - 1] === "0") end--;
  return {
    sign: start < 0 ? 0 : value.startsWith("-") ? -1 : 1,
    power: whole.length - start + Number(exponent),
    significant: digits.slice(start, end),
  };
}

function compareNumbers(a: string, b: string) {
  const x = parts(a),
    y = parts(b);
  if (x.sign !== y.sign) return x.sign - y.sign;
  if (!x.sign) return 0;
  if (x.power !== y.power) return (x.power - y.power) * x.sign;
  return (
    x.sign *
    (x.significant === y.significant
      ? 0
      : x.significant < y.significant
        ? -1
        : 1)
  );
}

export function orderedRows(rows: Row[], sort: Sort | null) {
  const entries = rows.map((row, i) => ({ row, i }));
  if (!sort) return entries;
  const { index, direction } = sort;
  const numbers = rows.every(
    (r) => r[index] === null || decimal.test(r[index]),
  );
  const collator = new Intl.Collator("en");
  return entries.sort(({ row: a }, { row: b }) => {
    const x = a[index],
      y = b[index];
    if (x === null || y === null) return x === y ? 0 : x === null ? 1 : -1;
    const diff = numbers ? compareNumbers(x, y) : collator.compare(x, y);
    return direction === "ascending" ? diff : -diff;
  });
}

function csvCell(value: string | null) {
  if (value === null) return "";
  // Quote every field and prefix formula-like text, including column names.
  const prefix =
    (/^[\s\p{Cc}\p{Cf}]*[=+@\-＝＋＠－]/u.test(value) &&
      !/^-[0-9]+(?:\.[0-9]+)?$/.test(value)) ||
    /^[\t\r\n]/.test(value);
  return '"' + (prefix ? "'" : "") + value.replaceAll('"', '""') + '"';
}

export function exportRows(
  result: Result,
  source: Row[],
  indices: number[],
  format: "csv" | "json",
) {
  const columns = indices.map((i) => ({ name: result.columns[i].name }));
  const rows = source.map((row) => indices.map((i) => row[i]));
  if (format === "csv")
    return (
      [columns.map((c) => c.name), ...rows]
        .map((row) => row.map(csvCell).join(","))
        .join("\r\n") + "\r\n"
    );
  return JSON.stringify(
    {
      columns,
      rows,
      tag: result.tag,
      total: result.total,
      loaded: result.rows.length,
      exported: rows.length,
    },
    null,
    2,
  );
}
