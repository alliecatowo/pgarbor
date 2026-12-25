// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createReporter } from "../lib/sentry.ts";

const report = createReporter(process.env.PGARBOR_SENTRY_DSN);
if (
  !report ||
  (process.env.VERCEL_ENV && process.env.VERCEL_ENV !== "production")
) {
  console.error(
    "Set PGARBOR_SENTRY_DSN on the operator host outside preview deployments.",
  );
  process.exitCode = 2;
} else {
  const id = await report("/", "route", true);
  if (id)
    console.log(
      "Sentry accepted the PGArbor delivery test. Look up event " + id,
    );
  else process.exitCode = 1;
}
