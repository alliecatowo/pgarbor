// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// A child can print arbitrary customer data. Do not parse its log lines or
// buffer partial records. Only the supervisor determines the event fields.
export function observe(
  component,
  child,
  stopping,
  ready,
  emit = console.error,
) {
  const event = (name, details = {}) =>
    emit(
      JSON.stringify({
        time: new Date().toISOString(),
        component,
        event: name,
        ...details,
      }),
    );
  let startup = false;
  let next = 0;
  child.stderr.on("data", () => {
    const now = Date.now();
    if (stopping()) return;
    if (!ready()) {
      if (!startup) event("startup_output");
      startup = true;
      return;
    }
    if (now < next) return;
    next = now + 60_000;
    event("diagnostic");
  });
  child.stderr.on("error", () => event("stream_error"));
  child.once("spawn", () => event("started"));
  child.once("error", () => event("process_error"));
  child.once("exit", (code, signal) =>
    event(stopping() ? "stopped" : "unexpected_exit", { code, signal }),
  );
}

// The one-shot controller returns a handful of operator decisions. Forward
// only known results, even if a dependency prints other text alongside them.
const failures = [
  "Control database is already bound to a different tenant",
  "Unknown organization",
  "Organization is in export-only mode",
  "Release empty team slots before reducing capacity",
  "Database migration already running",
  "Review Better Auth schema conflicts before applying",
  "Use organization <organization ID> <active|export-only|status>",
  "Use capacity <organization ID> <0-5 team slots>",
];
export function controlResult(
  { status, stdout, stderr, error },
  output = console,
) {
  if (error || status !== 0) {
    const lines = stderr?.split("\n") ?? [];
    for (const message of failures) {
      if (lines.includes("Control database: " + message)) {
        output.error("Control database: " + message);
        break;
      }
    }
    throw Error();
  }
  for (const line of stdout.split("\n")) {
    if (
      /^(Tenant binding verified|Control database runtime grants verified|Organization project access (active|export-only \((owner|operator|owner and operator)\))|Team slots in use [0-5] \/ [0-5])$/.test(
        line,
      )
    )
      output.log(line);
  }
}
