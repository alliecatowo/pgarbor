import { authReady, getAuth, controlPool } from "@/lib/auth";
import { projects } from "@/lib/projects";
async function handle(
  request: Request,
  ctx: RouteContext<"/api/teams/[team]/projects">,
) {
  if (!authReady() || !process.env.PGARBOR_PROJECT_TEAMS?.trim())
    return new Response(null, { status: 404 });
  const session = await getAuth().api.getSession({ headers: request.headers });
  if (!session) return new Response(null, { status: 401 });
  const organizationId = session.session.activeOrganizationId;
  if (!organizationId) return new Response(null, { status: 403 });
  const { team } = await ctx.params;
  return projects(
    controlPool(),
    team,
    { userId: session.user.id, organizationId },
    request,
    new URL(process.env.BETTER_AUTH_URL!).origin,
  );
}
export { handle as GET, handle as POST };
