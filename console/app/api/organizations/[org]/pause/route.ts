// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { tenantFor } from "@/lib/tenants";
import { getAuth, controlPool } from "@/lib/auth";
import { ownerPause } from "@/lib/owner-pause";
async function handle(
  request: Request,
  ctx: RouteContext<"/api/organizations/[org]/pause">,
) {
  const tenant = tenantFor(request.headers.get("host"));
  const missing = () =>
    new Response(null, {
      status: 404,
      headers: { "Cache-Control": "private, no-store", Vary: "Cookie" },
    });
  if (!tenant || process.env.PGARBOR_SURFACE === "site") return missing();
  const session = await getAuth(tenant).api.getSession({
    headers: request.headers,
  });
  const { org } = await ctx.params;
  if (!session || session.session.activeOrganizationId !== org)
    return missing();
  return ownerPause(
    controlPool(tenant),
    org,
    session.user.id,
    request,
    tenant.origin,
    tenant.settings.PGARBOR_EXPORT_ONLY === "1",
  );
}
export { handle as GET, handle as PUT };
