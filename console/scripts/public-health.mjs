// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { keys, summarize, validate } from "../lib/service-status.ts";
import { appendFileSync } from "node:fs";

export async function inspect(
  request = fetch,
  now = Math.floor(Date.now() / 1000),
) {
  const results = [];
  async function check(name, path, verify) {
    const start = Date.now();
    let reason = "request failed";
    try {
      const response = await request("https://pgarbor.vercel.app" + path, {
        signal: AbortSignal.timeout(15000),
        redirect: "manual",
        cache: "no-store",
      });
      if (response.status !== 200) reason = "HTTP " + response.status;
      else {
        reason = "unexpected response";
        reason = await verify(response);
      }
    } catch {
      /* Never include an upstream body or error in public logs. */
    }
    results.push({ name, reason, elapsed: Date.now() - start });
  }
  await Promise.all([
    check("Console", "/console", async (r) =>
      (await r.text()).includes("<title>Console · PGArbor</title>")
        ? null
        : "missing console title",
    ),
    check("Sign-in options", "/api/free/providers", async (r) =>
      typeof (await r.json()).github === "boolean"
        ? null
        : "invalid provider flags",
    ),
    check("Status page", "/status", async (r) =>
      (await r.text()).includes("Reading the checks")
        ? null
        : "missing status guide",
    ),
    check("Scheduled checks", "/api/free/status", async (r) => {
      const report = validate(await r.json());
      if (Math.abs(report.now - now) > 120)
        return "report clock differs by over two minutes";
      if (!report.samples.length) return "missing sample";
      const problems = keys.flatMap((key) => {
        const { state } = summarize({ ...report, now }, key);
        return state === "Passed" ? [] : [key + " " + state.toLowerCase()];
      });
      return problems.length ? problems.join(", ") : null;
    }),
  ]);
  return results;
}
if (import.meta.main) {
  const results = await inspect();
  const lines = [
    "## Public PGArbor checks",
    new Date().toISOString(),
    "",
    ...results.map(
      (r) =>
        "- " +
        r.name +
        " — " +
        (r.reason || "passed") +
        " (" +
        r.elapsed +
        " ms)",
    ),
  ];
  console.log(lines.join("\n"));
  if (process.env.GITHUB_STEP_SUMMARY)
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, lines.join("\n") + "\n");
  if (results.some((r) => r.reason)) process.exitCode = 1;
}
