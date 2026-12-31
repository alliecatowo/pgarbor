// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { freeOrigin } from "@/lib/free";
import { statusFeed, validate } from "@/lib/service-status";

export async function GET(request: Request) {
  const config = freeOrigin(request.headers.get("host"));
  if (!config) return new Response(null, { status: 404 });
  try {
    const upstream = await fetch(config.upstream + "/api/free/status", {
      headers: {
        "x-pgarbor-gateway": config.key,
        "x-pgarbor-client":
          request.headers.get("x-vercel-forwarded-for")?.split(",")[0].trim() ||
          "127.0.0.1",
      },
      redirect: "error",
      cache: "no-store",
      signal: AbortSignal.timeout(10000),
    });
    if (!upstream.ok) throw Error();
    const report = validate(await upstream.json());
    if (Math.abs(report.now - Date.now() / 1000) > 120) throw Error();
    return new Response(statusFeed(report), {
      headers: {
        "Content-Type": "application/atom+xml; charset=utf-8",
        "Cache-Control": "public, max-age=60, s-maxage=60",
      },
    });
  } catch {
    return new Response(null, {
      status: 503,
      headers: { "Cache-Control": "no-store", "Retry-After": "60" },
    });
  }
}
