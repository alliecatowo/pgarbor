// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { userAgentFromString } from "next/server";
import { freeOrigin } from "@/lib/free";
const empty = (status: number) =>
  new Response(null, { status, headers: { "cache-control": "no-store" } });
async function handle(request: Request) {
  const config = freeOrigin(request.headers.get("host"));
  if (!config) return empty(404);
  const url = new URL(request.url);
  const origin = request.headers.get("origin");
  const callback =
    request.method === "GET" &&
    /^\/api\/free\/callback\/(github|sso-[a-z-]+)$/.test(url.pathname);
  const job =
    url.pathname === "/api/free/sql" ||
    url.pathname === "/api/free/github/query" ||
    url.pathname === "/api/free/github/backup" ||
    url.pathname === "/api/free/github/check" ||
    url.pathname === "/api/free/github/preview";
  const connection = url.pathname === "/api/free/sql/connection";
  const metrics = url.pathname === "/api/free/metrics";
  if (
    (job || metrics || connection) &&
    (request.method !== (metrics || connection ? "GET" : "POST") ||
      request.headers.has("cookie") ||
      request.headers.has("origin") ||
      url.search)
  )
    return empty(403);
  if (
    (!job && request.method !== "GET" && origin !== config.origin) ||
    (origin && origin !== config.origin) ||
    (!callback && request.headers.get("sec-fetch-site") === "cross-site")
  )
    return empty(403);
  if (!/^\/api\/free\/[a-z-]+(?:\/[a-z-]+)?$/.test(url.pathname))
    return empty(404);
  const headers = new Headers({
    "x-pgarbor-gateway": config.key,
    "x-pgarbor-client":
      request.headers.get("x-vercel-forwarded-for")?.split(",")[0].trim() ||
      "127.0.0.1",
  });
  if (
    callback ||
    /^\/api\/free\/(sign-up|sign-in|passkey|login)\//.test(url.pathname) ||
    url.pathname === "/api/free/change-password"
  ) {
    const { browser, os } = userAgentFromString(
      (request.headers.get("user-agent") || "").slice(0, 512),
    );
    const family = [
      "Chrome",
      "Firefox",
      "Safari",
      "Mobile Safari",
      "Edge",
      "Opera",
      "Samsung Internet",
    ].find((name) => name === browser.name);
    const system = [
      "Windows",
      "Mac OS",
      "Linux",
      "Android",
      "iOS",
      "Chromium OS",
      "Ubuntu",
    ].find((name) => name === os.name);
    headers.set(
      "user-agent",
      "PGArbor/1 " + (family || "Browser") + (system ? " on " + system : ""),
    );
  }
  for (const name of [
    "content-type",
    "origin",
    "x-revision",
    "x-project-name",
    "x-workspace-owner",
  ]) {
    const value = request.headers.get(name);
    if (value) headers.set(name, value);
  }
  if (job || metrics || connection) {
    const bearer = request.headers.get("authorization");
    if (metrics && !/^Bearer pgam_[a-f0-9]{64}$/.test(bearer ?? ""))
      return empty(401);
    if (!bearer?.startsWith("Bearer ") || bearer.length > 16384)
      return empty(403);
    headers.set("authorization", bearer);
  }
  const cookies = request.headers
    .get("cookie")
    ?.split(/;\s*/)
    .filter(
      (c) =>
        /^(?:__Secure-)?pgarbor-free\./.test(c) ||
        c.startsWith("__Host-pgarbor-free.mail="),
    );
  if (cookies?.length) headers.set("cookie", cookies.join("; "));
  let body;
  if (request.body) {
    const limit =
      request.method === "PUT" ||
      (request.method === "POST" && url.pathname === "/api/free/saved-queries")
        ? 1048576
        : 32768;
    const reader = request.body.getReader();
    const parts: Uint8Array[] = [];
    let size = 0;
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      size += value.length;
      if (size > limit) {
        await reader.cancel();
        return empty(413);
      }
      parts.push(value);
    }
    body = Buffer.concat(parts);
  }
  try {
    const res = await fetch(config.upstream + url.pathname + url.search, {
      method: request.method,
      headers,
      body,
      cache: "no-store",
      redirect: "manual",
      signal: AbortSignal.timeout(15000),
    });
    const out = new Headers({
      "cache-control": "private, no-store",
      "x-content-type-options": "nosniff",
    });
    for (const name of [
      "content-type",
      "x-revision",
      "retry-after",
      "x-pgarbor-request-id",
    ]) {
      const value = res.headers.get(name);
      if (value) out.set(name, value);
    }
    for (const cookie of res.headers.getSetCookie())
      out.append("set-cookie", cookie);
    if (callback) {
      out.set("referrer-policy", "no-referrer");
      out.set(
        "location",
        config.origin +
          "/console" +
          (res.headers.get("location") === config.origin + "/console"
            ? ""
            : url.pathname.endsWith("/github")
              ? "?login=failed"
              : "?login=sso"),
      );
      return new Response(null, { status: 303, headers: out });
    }
    return new Response(res.body, { status: res.status, headers: out });
  } catch {
    return empty(503);
  }
}
export { handle as GET, handle as PUT, handle as POST, handle as DELETE };
