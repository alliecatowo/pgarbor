// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// Tail delivery is asynchronous. Missing receipts stay unknown. A retry,
// deleted account or expired admission must never create usage.
const duration = (n) => Number.isSafeInteger(n) && n >= 0;
const meter = {
  async tail(events, env) {
    const writes = [];
    for (const event of events) {
      // Wrangler prefixes log arguments and leaves scriptName null locally.
      const local = event.scriptName === null;
      if (
        (!local && event.scriptName !== "pgarbor-sql") ||
        !duration(event.cpuTime) ||
        !duration(event.wallTime)
      )
        continue;
      const markers = event.logs.flatMap(({ message }) => {
        if (!Array.isArray(message)) return [];
        if (
          local
            ? message.length !== 2 || message[0] !== "[pgarbor-sql]"
            : message.length !== 1
        )
          return [];
        const line = message.at(-1);
        return typeof line === "string" &&
          /^pgarbor:sql:[0-9a-f]{32}$/.test(line)
          ? [line.slice("pgarbor:sql:".length)]
          : [];
      });
      if (markers.length !== 1) continue;
      writes.push(
        env.DB.prepare(
          `INSERT INTO sql_timing(admission,cpu_ms,wall_ms)
      SELECT id,?,? FROM request_meter WHERE trace=? AND units=1
      ON CONFLICT(admission) DO NOTHING`,
        ).bind(event.cpuTime, event.wallTime, markers[0]),
      );
      if (writes.length === 50) await env.DB.batch(writes.splice(0));
    }
    if (writes.length) await env.DB.batch(writes);
  },
};
export default meter;
