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
    !Array.isArray(value.samples) ||
    value.samples.length > 1100
  )
    throw Error("Invalid report");
  let previous = value.now + 1;
  for (const item of value.samples) {
    if (
      !Number.isSafeInteger(item.checked) ||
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
