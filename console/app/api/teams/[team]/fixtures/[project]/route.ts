import { tenantFor } from "@/lib/tenants";
import { controlPool } from "@/lib/auth";
import { fixture } from "@/lib/fixtures";
export async function POST(
  request: Request,
  ctx: RouteContext<"/api/teams/[team]/fixtures/[project]">,
) {
  const tenant = tenantFor(request.headers.get("host"));
  if (
    !tenant ||
    tenant.settings.PGARBOR_EXPORT_ONLY === "1" ||
    !tenant.settings.PGARBOR_CI_FIXTURES
  )
    return new Response(null, {
      status: 404,
      headers: { "Cache-Control": "private, no-store" },
    });
  const { team, project } = await ctx.params;
  return fixture(
    controlPool(tenant),
    team,
    project,
    request,
    tenant.origin,
    undefined,
    tenant.settings,
  );
}
