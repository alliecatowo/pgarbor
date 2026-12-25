import Console from "@/components/console";
import { authReady } from "@/lib/auth";
export default function Home() {
  return (
    <Console
      identity={authReady()}
      pilot={Boolean(process.env.PGARBOR_PROJECT_TEAMS?.trim())}
    />
  );
}
