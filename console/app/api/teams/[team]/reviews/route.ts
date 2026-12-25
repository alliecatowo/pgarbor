import { tenantFor } from "@/lib/tenants";
import { getAuth, controlPool } from "@/lib/auth";
import { reviews } from "@/lib/reviews";
async function handle(
  request: Request,
  ctx: RouteContext<"/api/teams/[team]/reviews">,
) {
  const tenant = tenantFor(request.headers.get("host"));
  if (
    !tenant ||
    !tenant.settings.PGARBOR_REVIEW_REPOS ||
    !tenant.settings.PGARBOR_PROJECT_TEAMS?.trim()
  )
    return new Response(null, { status: 404 });
  const session = await getAuth(tenant).api.getSession({
    headers: request.headers,
  });
  if (!session) return new Response(null, { status: 401 });
  const organizationId = session.session.activeOrganizationId;
  if (!organizationId) return new Response(null, { status: 403 });
  const { team } = await ctx.params;
  return reviews(
    controlPool(tenant),
    team,
    { userId: session.user.id, organizationId },
    request,
    tenant.origin,
    undefined,
    tenant.settings,
  );
}
export { handle as GET, handle as POST };
