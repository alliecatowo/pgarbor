// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import "server-only";
export function freeOrigin(host: string | null) {
  const key = process.env.PGARBOR_FREE_GATEWAY;
  const upstream = process.env.PGARBOR_FREE_WORKER;
  if (
    !key ||
    !upstream ||
    process.env.PGARBOR_SURFACE !== "site" ||
    process.env.PGARBOR_TENANTS ||
    process.env.DATABASE_URL
  )
    return null;
  const dev =
    host === "localhost:8149" &&
    upstream === "http://127.0.0.1:8792" &&
    !process.env.VERCEL;
  if (
    !dev &&
    (host !== "pgarbor.vercel.app" ||
      process.env.VERCEL_ENV !== "production" ||
      !/^https:\/\/pgarbor-free\.[a-z0-9-]+\.workers\.dev$/.test(upstream))
  )
    return null;
  return {
    key,
    upstream,
    origin: dev ? "http://localhost:8149" : "https://pgarbor.vercel.app",
  };
}
