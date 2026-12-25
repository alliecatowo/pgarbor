import { authReady, controlPool } from "@/lib/auth";
import { fixture } from "@/lib/fixtures";
export async function POST(
  request: Request,
  ctx: RouteContext<"/api/teams/[team]/fixtures/[project]">,
) {
  if (!authReady() || !process.env.PGARBOR_CI_FIXTURES)
    return new Response(null, {
      status: 404,
      headers: { "Cache-Control": "private, no-store" },
    });
  const { team, project } = await ctx.params;
  return fixture(
    controlPool(),
    team,
    project,
    request,
    new URL(process.env.BETTER_AUTH_URL!).origin,
  );
}
