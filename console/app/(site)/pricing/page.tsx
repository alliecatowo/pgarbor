import Pilot from "./pilot";
import { headers } from "next/headers";
import { freeOrigin } from "@/lib/free";
import Plans from "@/components/plans";
import Link from "next/link";
import { Frame } from "../frame";
export const metadata = {
  title: "Pricing",
  description:
    "Compare proposed PGArbor plans using your team size, pull request workload, compute, storage and backup requirements.",
  alternates: { canonical: "/pricing/" },
};
export default async function Pricing() {
  const free = !!freeOrigin((await headers()).get("host"));
  return (
    <Frame>
      <div className="bound rates">
        <p className="kicker">PGArbor Cloud · Paid plans coming soon</p>
        <h1>
          Price the way
          <br />
          your team works.
        </h1>
        <p className="lede">
          See what another repository, a week of backups or more PR previews
          would cost. Compare monthly and annual proposals before you commit.
        </p>
        <section className="local">
          <div>
            <b>Local · $0 for eligible use</b>
            <p>Run the CLI, dashboard and bindings on your own hardware.</p>
          </div>
          <Link href="/install/">Install PGArbor →</Link>
        </section>
        {free && (
          <section className="local">
            <div>
              <b>Free cloud preview · $0</b>
              <p>
                One private project, up to 1 MiB including branches. Browser
                SQL, 120 Cloud SQL requests per UTC day, two previous saves, two
                24-hour{" "}
                <Link href="/docs/platform/#database-previews">
                  database previews
                </Link>{" "}
                and .pga downloads. Limited to 100 accounts.{" "}
                <Link href="/limits/">Check your workload and file size</Link>.
                Already using PGArbor?{" "}
                <Link href="/docs/platform/#plan-capacity-from-your-history">
                  Estimate from your usage
                </Link>{" "}
                in the console.
              </p>
            </div>
            <Link href="/console">Start free →</Link>
          </section>
        )}
        <Plans />
        {free ? (
          <Pilot />
        ) : (
          <section id="pilot" className="local">
            <b>Interested in a paid pilot?</b>
            <a href="https://pgarbor.vercel.app/pricing/#pilot">
              Manage interest on the hosted site →
            </a>
          </section>
        )}
        <section className="local">
          <div>
            <b>Planning a wider rollout?</b>
            <p>
              Download your estimate above. Load it into the evaluation planner
              to check capacity and prepare a brief for your team.
            </p>
          </div>
          <Link href="/enterprise/#evaluation">Plan an evaluation →</Link>
        </section>
        <div className="prose">
          <h2>What happens at the limit?</h2>
          <p>
            We plan to warn you before a cap and pause new work at the limit. No
            automatic overages.{" "}
            <Link href="/docs/platform/">Explore the private pilot</Link>.
          </p>
          <h2>Who can use the local edition?</h2>
          <p>
            New first-party work uses PolyForm Small Business 1.0.0. Review the
            worker and revenue thresholds, related companies and earlier grants
            in the{" "}
            <a href="https://github.com/alliecatowo/pgarbor/blob/main/LICENSING.md">
              licensing guide
            </a>
            .{" "}
            <Link href="/enterprise/#licensing">
              Review enterprise requirements →
            </Link>
          </p>
        </div>
      </div>
    </Frame>
  );
}
