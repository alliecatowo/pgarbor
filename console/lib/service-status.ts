// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export const services = {
  console: ["Web console", "Fetch the console page and verify its title."],
  gateway: ["Cloud gateway", "Read sign-in options through the public API."],
  compute: ["SQL compute", "Run SELECT 6 × 7 in a fresh engine and verify 42."],
} as const;
export type Service = keyof typeof services;
export const keys = Object.keys(services) as Service[];
type Sample = Record<Service, 0 | 1> & { checked: number };
export type Report = { now: number; samples: Sample[] };
export function validate(value: Report) {
  if (
    !Number.isSafeInteger(value.now) ||
    value.now < 0 ||
    value.now > 253402300799 ||
    !Array.isArray(value.samples) ||
    value.samples.length > 1100
  )
    throw Error("Invalid report");
  let previous = value.now + 1;
  for (const item of value.samples) {
    if (
      !Number.isSafeInteger(item.checked) ||
      item.checked < 0 ||
      item.checked >= previous ||
      item.checked < value.now - 7 * 86400 ||
      keys.some((k) => item[k] !== 0 && item[k] !== 1)
    )
      throw Error("Invalid sample");
    previous = item.checked;
  }
  return value;
}
export function summarize({ now, samples }: Report, key: Service) {
  const last = samples[0];
  const state =
    !last || now - last.checked > 900
      ? "Unknown"
      : last[key]
        ? "Passed"
        : "Failed";
  const hours = Array.from({ length: 24 }, (_, i) => {
    const start = now - (24 - i) * 3600;
    const group = samples.filter(
      (s) => s.checked > start && s.checked <= start + 3600,
    );
    const failed = group.filter((s) => !s[key]).length;
    return { start, count: group.length, failed };
  });
  const failures = samples.filter((s) => !s[key]);
  return { state, hours, failures };
}

export type CheckEvent = {
  at: number;
  kind: "failed" | "passed" | "gap" | "resumed";
  affected: Service[];
  title: string;
  detail: string;
};

export function checkEvents({ now, samples }: Report) {
  const events: CheckEvent[] = [];
  for (const [i, sample] of samples.entries()) {
    const previous = samples[i + 1];
    const next = samples[i - 1]?.checked ?? now;
    if (next - sample.checked > 900)
      events.push({
        at: sample.checked + 901,
        kind: "gap",
        affected: [],
        title: "Monitoring gap",
        detail:
          "More than 15 minutes since the last sample. Service health is unknown during this gap.",
      });
    const failed = keys.filter((k) => !sample[k]);
    if (failed.length)
      events.push({
        at: sample.checked,
        kind: "failed",
        affected: failed,
        title: "Check failed",
        detail: failed.map((k) => services[k][0]).join(", "),
      });
    if (!previous) continue;
    if (sample.checked - previous.checked > 900) {
      events.push({
        at: sample.checked,
        kind: "resumed",
        affected: [],
        title: "Monitoring resumed",
        detail:
          "First sample after a gap. " +
          (failed.length ? "Some checks failed." : "All checks passed."),
      });
      continue;
    }
    const recovered = keys.filter((k) => sample[k] && !previous[k]);
    if (recovered.length)
      events.push({
        at: sample.checked,
        kind: "passed",
        affected: recovered,
        title: "Passed after failure",
        detail: recovered.map((k) => services[k][0]).join(", "),
      });
  }
  return events;
}
export function samplesCsv({ samples }: Report) {
  return (
    [
      "checked_utc,console,gateway,compute",
      ...samples.map((s) =>
        [
          new Date(s.checked * 1000).toISOString(),
          ...keys.map((k) => s[k]),
        ].join(","),
      ),
    ].join("\r\n") + "\r\n"
  );
}

export function statusFeed(report: Report) {
  const base = "https://pgarbor.vercel.app/status";
  const iso = (at: number) => new Date(at * 1000).toISOString();
  const events = checkEvents(report);
  const latest = report.samples[0];
  if (!latest) throw Error("No monitoring history");
  const escape = (text: string) =>
    text
      .replaceAll("&", "&amp;")
      .replaceAll("<", "&lt;")
      .replaceAll(">", "&gt;");
  return `<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
<title>PGArbor Cloud checks</title>
<id>${base}.atom</id>
<link rel="self" href="${base}.atom"/>
<link href="${base}/"/>
<author><name>PGArbor</name></author>
<updated>${iso(Math.max(latest.checked, events[0]?.at ?? 0))}</updated>
${events
  .map(
    (e) => `<entry>
<id>${base}.atom#${e.at}-${e.kind}</id>
<title>${escape(e.title + (e.affected.length ? " · " + e.detail : ""))}</title>
<link href="${base}/#check-history"/>
<updated>${iso(e.at)}</updated>
<summary>${escape(e.detail)}</summary>
</entry>`,
  )
  .join("\n")}
</feed>`;
}
