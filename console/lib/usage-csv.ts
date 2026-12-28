// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export const scopes = {
  project: "My project",
  preview: "Preview SQL",
  migration: "Migration tests",
  github: "GitHub Actions",
  editor: "Editing another project",
  review: "Reviewing another preview",
  unclassified: "Earlier requests",
};
export const channels = {
  sql: "SQL results and errors",
  file: "Database downloads",
  backup: "Encrypted GitHub exports",
  monitor: "Monitoring scrapes",
  api: "Other account API",
};
type Channel = keyof typeof channels;
const channelKeys = Object.keys(channels) as Channel[];
export const parts = {
  current_bytes: ["Current file", "bg-emerald-600"],
  history_bytes: ["Save history", "bg-sky-600"],
  checkpoint_bytes: ["Protected checkpoint", "bg-violet-500"],
  preview_bytes: ["Database previews", "bg-amber-500"],
  staged_bytes: ["Tested migration", "bg-rose-500"],
};
type Scope = keyof typeof scopes;
type Part = keyof typeof parts;
export type Usage = {
  today: string;
  report_id: string;
  since: string;
  transfer_start?: string;
  transfers?: { day: string; scope: Channel; bytes: number }[];
  daily_limit: number;
  recorded_today: number;
  used: number;
  storage: null | Record<Part | "total_bytes" | "active_previews", number>;
  requests: {
    day: string;
    scope: Scope;
    requests: number;
    timed: number;
    cpu_ms: number | null;
    wall_ms: number | null;
  }[];
  samples: {
    day: string;
    mean_bytes: number;
    peak_bytes: number;
    samples: number;
  }[];
};
const categories = Object.keys(scopes) as Scope[];
type Meter = Pick<
  Usage,
  | "today"
  | "report_id"
  | "since"
  | "transfer_start"
  | "requests"
  | "samples"
  | "transfers"
>;
export function usageDays(data: Meter) {
  const { today } = data;
  const days = Array.from({ length: 31 }, (_, i) => {
    const day = new Date(Date.parse(today) + (i - 30) * 86400000)
      .toISOString()
      .slice(0, 10);
    const requests = data.requests.filter((r) => r.day === day);
    const transfers = data.transfers?.filter((t) => t.day === day) ?? [];
    const measured = Boolean(data.transfer_start && day >= data.transfer_start);
    const responseBytes = transfers.reduce((sum, t) => sum + t.bytes, 0);
    const total = requests.reduce((n, r) => n + r.requests, 0);
    const sample = data.samples.find((s) => s.day === day);
    const timed = requests.reduce((n, r) => n + r.timed, 0);
    const cpu = requests.reduce((n, r) => n + (r.cpu_ms ?? 0), 0);
    const wall = requests.reduce((n, r) => n + (r.wall_ms ?? 0), 0);
    return {
      day,
      total,
      requests,
      sample,
      timed,
      cpu,
      wall,
      transfers,
      measured,
      responseBytes,
      covered: day >= data.since,
    };
  });
  return days;
}
export function usageCsv(data: Meter) {
  const { today } = data;
  const days = usageDays(data);
  const rows = [
    [
      "day_utc",
      "requests",
      ...categories,
      "storage_samples",
      "mean_image_bytes",
      "peak_image_bytes",
      "timed_requests",
      "sql_cpu_ms",
      "sql_wall_ms",
      "report_id",
      "transfer_full_day",
      ...channelKeys.map((k) => k + "_response_bytes"),
    ],
    ...days.map((d) => [
      d.day,
      d.covered ? d.total : "",
      ...categories.map((k) =>
        !d.covered
          ? ""
          : (d.requests.find((r) => r.scope === k)?.requests ?? 0),
      ),
      d.covered ? (d.sample?.samples ?? 0) : "",
      d.sample?.mean_bytes ?? "",
      d.sample?.peak_bytes ?? "",
      d.covered ? d.timed : "",
      d.timed ? d.cpu : "",
      d.timed ? d.wall : "",
      data.report_id,
      d.measured
        ? Number(d.day !== data.transfer_start && d.day !== today)
        : "",
      ...channelKeys.map((k) =>
        d.measured ? (d.transfers.find((t) => t.scope === k)?.bytes ?? 0) : "",
      ),
    ]),
  ];
  return rows.map((row) => row.join(",")).join("\r\n") + "\r\n";
}
