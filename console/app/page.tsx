import Console from "@/components/console";
import { tenantFor } from "@/lib/tenants";
import { headers } from "next/headers";
import { Suspense } from "react";

function workspace(host: string | null) {
  const tenant = tenantFor(host);
  return (
    <Console
      identity={tenant?.provider ?? null}
      pilot={!!tenant?.settings.PGARBOR_PROJECT_TEAMS?.trim()}
    />
  );
}
async function HostedWorkspace() {
  return workspace((await headers()).get("host"));
}
export default function Home() {
  if (process.env.PGARBOR_TENANTS === undefined) return workspace(null);
  return (
    <Suspense fallback={<p className="p-5">Opening workspace…</p>}>
      <HostedWorkspace />
    </Suspense>
  );
}
