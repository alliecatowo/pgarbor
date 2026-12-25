// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import type { Instrumentation } from "next";
import { createReporter } from "./lib/sentry.ts";

let report: ReturnType<typeof createReporter>;

export function register() {
  if (
    process.env.NODE_ENV !== "production" ||
    (process.env.VERCEL_ENV && process.env.VERCEL_ENV !== "production")
  )
    return;
  report = createReporter(process.env.PGARBOR_SENTRY_DSN);
}

export const onRequestError: Instrumentation.onRequestError = async (
  _error,
  _request,
  context,
) => {
  await report?.(context.routePath, context.routeType);
};
