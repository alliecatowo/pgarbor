// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { tenantFor } from "@/lib/tenants";
import { controlPool } from "@/lib/auth";
import { webhook } from "@/lib/review-webhook";

export async function POST(request: Request) {
  const tenant = tenantFor(request.headers.get("host"));
  if (
    !tenant ||
    tenant.settings.PGARBOR_EXPORT_ONLY === "1" ||
    !tenant.settings.PGARBOR_REVIEW_REPOS ||
    !tenant.settings.PGARBOR_REVIEW_WEBHOOK_SECRET
  )
    return new Response(null, { status: 404 });
  return webhook(controlPool(tenant), request, undefined, tenant.settings);
}
