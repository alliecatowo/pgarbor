// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { canCreate } from "@/lib/admission";
import { getAuth } from "@/lib/auth";
import { tenantFor } from "@/lib/tenants";

export async function GET(request: Request) {
  const tenant = tenantFor(request.headers.get("host"));
  const headers = { "Cache-Control": "private, no-store", Vary: "Cookie" };
  if (!tenant) return new Response(null, { status: 404, headers });
  const session = await getAuth(tenant).api.getSession({
    headers: request.headers,
  });
  return Response.json(
    {
      invitationOnly: tenant.creators !== null,
      canCreate: !!session && canCreate(tenant.creators, session.user),
    },
    { headers },
  );
}
