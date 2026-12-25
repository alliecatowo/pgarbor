import Console from "@/components/console";
import { authReady } from "@/lib/auth";
export default function Home() {
  return <Console identity={authReady()} />;
}
