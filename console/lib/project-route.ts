// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { tenantFor } from "@/lib/tenants";
import { getAuth, controlPool } from "@/lib/auth";
import { projects } from "@/lib/projects";
export function teamRoute(handler: typeof projects) {
  return async function handle(
    request: Request,
    ctx: { params: Promise<{ team: string }> },
  ) {
    const tenant = tenantFor(request.headers.get("host"));
    if (!tenant) return new Response(null, { status: 404 });
    const session = await getAuth(tenant).api.getSession({
      headers: request.headers,
    });
    if (!session) return new Response(null, { status: 401 });
    const organizationId = session.session.activeOrganizationId;
    if (!organizationId) return new Response(null, { status: 403 });
    const { team } = await ctx.params;
    return handler(
      controlPool(tenant),
      team,
      { userId: session.user.id, organizationId },
      request,
      tenant.origin,
      tenant.settings,
    );
  };
}
export const projectRequest = teamRoute(projects);
