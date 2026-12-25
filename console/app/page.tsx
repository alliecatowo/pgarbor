import Console from "@/components/console";
import { authReady } from "@/lib/auth";
import { identityProvider } from "@/lib/identity";
export default function Home() {
  return (
    <Console
      identity={authReady() ? identityProvider() : null}
      pilot={Boolean(process.env.PGARBOR_PROJECT_TEAMS?.trim())}
    />
  );
}
