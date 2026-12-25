import Console from "@/components/console";
import { tenantFor } from "@/lib/tenants";
import { headers } from "next/headers";

export const metadata = { title: "Console" };

export default async function Workspace() {
  const tenant = tenantFor((await headers()).get("host"));
  return <Console identity={tenant?.provider ?? null} pilot={!!tenant} />;
}
