import { headers } from "next/headers";
import { freeOrigin } from "@/lib/free";
import { connection } from "next/server";
import Image from "next/image";
import Link from "next/link";
import { ArrowRight, Terminal, Boxes, Users, Bot } from "lucide-react";
import { Frame, repo } from "./frame";
import { Snippet } from "./interactions";

async function latestRelease() {
  try {
    const res = await fetch(
      "https://api.github.com/repos/alliecatowo/pgarbor/releases?per_page=1",
      { next: { revalidate: 1800 }, signal: AbortSignal.timeout(2000) },
    );
    if (!res.ok) return;
    const [release] = await res.json();
    if (/^v[0-9][\w.-]{0,55}$/.test(release?.tag_name))
      return release.tag_name as string;
  } catch {
    return;
  }
}

export default async function Home() {
  await connection();
  const free = !!freeOrigin((await headers()).get("host"));
  const release = await latestRelease();
  return (
    <Frame>
      <section className="bound opening">
        <div>
          <a
            className="version"
            href={repo + "/releases" + (release ? "/tag/" + release : "")}
          >
            <span />
            {release ?? "Pre-alpha"} · GitHub releases <ArrowRight size={14} />
          </a>
          <h1>
            Branch your
            <br />
            <em>database.</em>
          </h1>
          <p className="lede">
            {free
              ? "Create a database, test a migration on a branch and take every branch home in one file. Start free with a private 1 MiB database and two previous saves."
              : "One file for your data and every branch. Try a migration, give an agent its own copy, and take the exact result home."}
          </p>
          <div className="actions">
            <Link
              prefetch={false}
              href={free ? "/console" : "/demo/"}
              className="cta"
            >
              <Terminal size={18} />
              {free ? "Start free" : "Try live SQL"}
            </Link>
            <Link href="/install/">
              Install locally <ArrowRight size={17} />
            </Link>
          </div>
          <p className="byline">
            <Link href="/what-is-pgarbor/" className="underline">
              What is PGArbor?
            </Link>{" "}
            ·{" "}
            <Link href="/compatibility" className="underline">
              PostgreSQL 18.7 test results
            </Link>
          </p>
        </div>
        <Image
          unoptimized
          preload
          className="arbor"
          src="/arbor.png"
          width={1536}
          height={1024}
          alt="An oak on a floating island with bridges to two younger trees"
        />
      </section>
      <section className="bound use">
        <p className="kicker">From a laptop to a team</p>
        <h2>Pass the database with the pull request.</h2>
        <div className="paths">
          {(
            [
              [
                Boxes,
                "Local development",
                "Start with a single .pga file. Embed it in an app, connect a driver or use the local dashboard.",
                "dashboard",
                "Open the dashboard",
              ],
              [
                Bot,
                "Agent workspaces",
                "Give Codex or Claude Code a disposable copy and compare the rows before accepting a change.",
                "agents",
                "Connect an agent",
              ],
              [
                Users,
                "Team previews",
                "Pin related pull requests to one fixture. Review SQL, inspect activity and verify backup coverage in the private pilot.",
                "platform",
                "Explore the platform",
              ],
            ] as const
          ).map(([Icon, title, body, href, label]) => (
            <article key={title}>
              <Icon size={25} />
              <h3>{title}</h3>
              <p>{body}</p>
              <Link href={"/docs/" + href + "/"}>{label} →</Link>
            </article>
          ))}
        </div>
      </section>
      <div className="bound product-strip">
        <Link href="/cloud/">
          Cloud <ArrowRight size={16} />
        </Link>
        <Link href="/previews/">
          Database previews <ArrowRight size={16} />
        </Link>
        <Link href="/teams/">
          Teams <ArrowRight size={16} />
        </Link>
        <Link href="/templates/">
          Starter databases <ArrowRight size={16} />
        </Link>
        <Link href="/features/">
          All features <ArrowRight size={16} />
        </Link>
        <Link href="/use-cases/">
          Use cases <ArrowRight size={16} />
        </Link>
        <Link href="/integrations/">
          Integrations <ArrowRight size={16} />
        </Link>
        <Link href="/trust/">
          Trust center <ArrowRight size={16} />
        </Link>
      </div>
      <section className="bound install">
        <div>
          <p className="kicker">Your first database</p>
          <h2>Make a file. Start a branch.</h2>
          <p>
            Pre-alpha software for disposable development data.{" "}
            <Link href="/docs/compatibility/">Check compatibility</Link> before
            bringing your workload.
          </p>
        </div>
        <Snippet
          text={
            "cargo install --locked --git https://github.com/alliecatowo/pgarbor pgarbor-cli\npgarbor init dev.pga\npgarbor branch create preview --db dev.pga"
          }
        />
      </section>
    </Frame>
  );
}
