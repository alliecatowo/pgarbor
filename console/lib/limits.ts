// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export function level(value: number | null, cap: number) {
  if (value === null) return "Unknown";
  if (value > cap) return "Over limit";
  if (value === cap) return "At limit";
  return value * 5 >= cap * 4 ? "Near limit" : "Available";
}
