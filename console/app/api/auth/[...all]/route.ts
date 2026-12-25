import { tenantFor } from "@/lib/tenants";
import { getAuth } from "@/lib/auth";
import { toNextJsHandler } from "better-auth/next-js";
export async function GET(request: Request) {
  const tenant = tenantFor(request.headers.get("host"));
  if (!tenant)
    return Response.json({ message: "Identity is disabled." }, { status: 503 });
  return toNextJsHandler(getAuth(tenant)).GET(request);
}
export const POST = GET;
