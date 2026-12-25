import { tenantFor } from "@/lib/tenants";
import { getAuth, controlPool } from "@/lib/auth";
import { usage } from "@/lib/usage";

export async function GET(
  request: Request,
  ctx: RouteContext<"/api/organizations/[org]/usage">,
) {
  const tenant = tenantFor(request.headers.get("host"));
  const headers = { "Cache-Control": "private, no-store", Vary: "Cookie" };
  const missing = () => new Response(null, { status: 404, headers });
  if (!tenant || !tenant.settings.PGARBOR_PROJECT_TEAMS?.trim())
    return missing();
  const session = await getAuth(tenant).api.getSession({
    headers: request.headers,
  });
  const { org } = await ctx.params;
  if (!session || session.session.activeOrganizationId !== org)
    return missing();
  const result = await usage(
    controlPool(tenant),
    { organizationId: org, userId: session.user.id },
    new URL(request.url).searchParams.get("period") ?? "current",
    tenant.settings,
  );
  return result ? Response.json(result, { headers }) : missing();
}
