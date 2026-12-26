// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import type { Statement } from "./usage";

// Use the statement clock, even if the browser is in another month.
export function runCalendar(statement: Statement, teamId: string) {
  const start = new Date(statement.start);
  const end = new Date(statement.end);
  const days = new Date(
    Date.UTC(start.getUTCFullYear(), start.getUTCMonth() + 1, 0),
  ).getUTCDate();
  const today = end.getUTCDate();
  const actual = Array<number>(today).fill(0);
  for (const line of statement.lines) {
    if (line.teamId !== teamId) continue;
    for (const entry of line.sqlDays)
      actual[Number(entry.day.slice(-2)) - 1] += entry.runs;
  }
  const sample = actual.slice(Math.max(0, today - 8), today - 1);
  const rate = sample.length
    ? Math.ceil(sample.reduce((n, d) => n + d, 0) / sample.length)
    : 0;
  return {
    actual,
    days,
    today,
    cutoff: (end.getTime() - start.getTime()) / 86400000,
    rate,
    sampleDays: sample.length,
    month: statement.start.slice(0, 7),
  };
}

export type Calendar = ReturnType<typeof runCalendar>;

export function scenario(
  calendar: Calendar,
  extra: number,
  daily: number,
  limit: number | null,
) {
  const { actual, days, today, month } = calendar;
  let sum = 0;
  const recorded = [0, ...actual.map((n) => (sum += n))];
  const used = sum;
  const planned = [
    used,
    ...Array.from(
      { length: days - today + 1 },
      (_, i) => (sum += i === 0 ? extra : daily),
    ),
  ];
  const exceeded = limit === null ? -1 : planned.findIndex((n) => n > limit);
  return {
    used,
    recorded,
    planned,
    total: sum,
    overOn:
      exceeded <= 0
        ? null
        : month + "-" + String(today + exceeded - 1).padStart(2, "0"),
  };
}
