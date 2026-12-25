// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export const outcomeLabels = {
  outcomes: "SQL outcomes",
  successes: "SQL successes",
  sqlFailures: "SQL failures",
  disconnects: "SQL disconnects",
  statement: "Statement error",
  busy: "Runner busy",
  stopped: "Run stopped",
  unavailable: "Runner unavailable",
  unknown: "Unclassified failure",
} as const;
export type Outcome = keyof typeof outcomeLabels;
