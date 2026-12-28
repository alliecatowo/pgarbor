import FreeWorkspace from "@/components/free-workspace";
import { freeOrigin } from "@/lib/free";
import Console from "@/components/console";
import { tenantFor } from "@/lib/tenants";
import { headers } from "next/headers";

export const metadata = { title: "Console" };

export default async function Workspace({
  searchParams,
}: { searchParams?: Promise<{ local?: string }> } = {}) {
  const host = (await headers()).get("host");
  if (freeOrigin(host) && (await searchParams)?.local !== "1")
    return <FreeWorkspace />;
  const tenant = tenantFor(host);
  return <Console identity={tenant?.provider ?? null} pilot={!!tenant} />;
}
