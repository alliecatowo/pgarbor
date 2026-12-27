// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { APIError } from "better-auth/api";
import { getAuth } from "@/lib/auth";
import { tenantFor } from "@/lib/tenants";

// Treat the user agent as an untrusted hint. Never return its raw value.
function browser(agent: string) {
  if (/Edg(e|A|iOS)?\//.test(agent)) return "Edge";
  if (/Firefox\/|FxiOS\//.test(agent)) return "Firefox";
  if (/Chrome\/|CriOS\//.test(agent)) return "Chrome";
  if (/Safari\//.test(agent)) return "Safari";
  return "Browser";
}

export async function GET(request: Request) {
  const headers = { "Cache-Control": "private, no-store", Vary: "Cookie" };
  const empty = (status: number) => new Response(null, { status, headers });
  const tenant = tenantFor(request.headers.get("host"));
  if (!tenant) return empty(404);
  const api = getAuth(tenant).api;
  const options = { headers: request.headers };
  try {
    const signedIn = await api.getSession(options);
    if (!signedIn) return empty(401);
    const active = await api.listSessions(options);
    const sessions = active
      .map((item) => ({
        current: item.id === signedIn.session.id,
        browser: browser(item.userAgent ?? ""),
        started: new Date(item.createdAt).toISOString(),
        expires: new Date(item.expiresAt).toISOString(),
      }))
      .sort(
        (a, b) =>
          Number(b.current) - Number(a.current) ||
          b.started.localeCompare(a.started),
      );
    if (!sessions[0]?.current) return empty(401);
    return Response.json({ sessions }, { headers });
  } catch (error) {
    if (error instanceof APIError && [401, 403].includes(error.statusCode))
      return empty(error.statusCode);
    return empty(503);
  }
}
