// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export const workloadFields = [
  ["prs", "New PRs in 30 days", 1],
  ["runs", "Runs per PR", 1],
  ["seconds", "Compute seconds per run", 0],
  ["parallel", "Extra previews at peak", 1],
  ["image", "MB per preview", 0],
  ["transfer", "Outbound MB per run", 0],
] as const;
export type Workload = Record<(typeof workloadFields)[number][0], string>;
export const sampleWorkload: Workload = {
  prs: "60",
  runs: "3",
  seconds: "120",
  parallel: "3",
  image: "100",
  transfer: "2",
};
export function additions(input: Workload) {
  if (
    workloadFields.some(([key, , min]) => {
      const n = Number(input[key]);
      return (
        !input[key].trim() || !Number.isInteger(n) || n < min || n > 100000
      );
    })
  )
    return null;
  const runs = Number(input.prs) * Number(input.runs);
  const previews = Number(input.parallel);
  if (previews > Number(input.prs)) return null;
  return {
    runs,
    previews,
    compute_hours: (runs * Number(input.seconds)) / 3600,
    storage_gb: (previews * Number(input.image)) / 1000,
    egress_gb: (runs * Number(input.transfer)) / 1000,
  };
}
