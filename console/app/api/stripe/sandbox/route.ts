// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { tenantFor } from "@/lib/tenants";
import { controlPool } from "@/lib/auth";
import { receive } from "@/lib/sandbox-events";

export async function POST(request: Request) {
  const tenant = tenantFor(request.headers.get("host"));
  if (
    process.env.PGARBOR_SURFACE === "site" ||
    !tenant?.bound ||
    !tenant.sandbox
  )
    return new Response(null, { status: 404 });
  return receive(controlPool(tenant), tenant.sandbox, request);
}
