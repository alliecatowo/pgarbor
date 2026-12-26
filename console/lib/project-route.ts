// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { tenantFor } from "@/lib/tenants";
import { getAuth, controlPool } from "@/lib/auth";
import { coverage } from "./coverage";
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
export const projectRequest = teamRoute(
  async (pool, team, actor, request, origin, settings) => {
    const response = await projects(
      pool,
      team,
      actor,
      request,
      origin,
      settings,
    );
    if (
      (!process.env.PGARBOR_COVERAGE && !process.env.PGARBOR_COMPUTE_SOCKET) ||
      request.method !== "GET" ||
      !response.ok ||
      response.headers.get("Content-Type") !== "application/json"
    )
      return response;
    const data = await response.json();
    if (data.manage && data.projects?.length) {
      data.serverSql = !data.exportOnly && !!process.env.PGARBOR_COMPUTE_SOCKET;
      if (process.env.PGARBOR_COVERAGE)
        data.coverage = await coverage(
          origin,
          settings?.PGARBOR_OIDC_ISSUER,
          actor.organizationId,
          team,
          data.projects,
        );
    }
    return Response.json(data, { headers: response.headers });
  },
);
