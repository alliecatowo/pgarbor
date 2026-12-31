import Link from "next/link";
import Form from "next/form";
import { ArrowUpRight, Search, CheckCircle2, CircleDashed } from "lucide-react";
import { Frame, repo } from "../frame";
import report from "./report.json";

export const metadata = {
  title: "PostgreSQL compatibility",
  alternates: { canonical: "/compatibility" },
};
const modes = ["open", "embedded", "server"] as const;
const labels = {
  all: "All cases",
  open: "Open",
  embedded: "Embedded passes",
  server: "Wire passes",
};
const issues: Record<string, string> = report.issues;
const cases = modes.flatMap((mode) =>
  report[mode].map((path) => ({
    path,
    mode,
    terms: normalize(path.replace(/\.yaml$/, "")),
  })),
);
const size = 20;
const count = (n: number) => n.toLocaleString("en-US");
function normalize(s: string) {
  return s.toLowerCase().replace(/[-_./]+/g, " ");
}
type Params = Promise<Record<string, string | string[] | undefined>>;
export default async function Compatibility({
  searchParams,
}: {
  searchParams: Params;
}) {
  const { q, mode, page } = await searchParams;
  const term = typeof q === "string" ? q.trim().slice(0, 100) : "";
  const words = normalize(term).split(/\s+/);
  const selected = modes.find((key) => key === mode) ?? "all";
  const matches = cases.filter((c) =>
    words.every((word) => c.terms.includes(word)),
  );
  const filtered = matches.filter(
    (c) => selected === "all" || c.mode === selected,
  );
  const pages = Math.max(1, Math.ceil(filtered.length / size));
  const current =
    typeof page === "string" && /^\d+$/.test(page)
      ? Math.min(pages, Math.max(1, Number(page)))
      : 1;
  const link = (filter: string, n = 1) =>
    "/compatibility?" +
    new URLSearchParams({ q: term, mode: filter, page: String(n) }) +
    "#results";
  return (
    <Frame>
      <div className="bound py-12 sm:py-20">
        <p className="kicker">PostgreSQL 18.7 · Recorded tests</p>
        <h1>Compatibility report</h1>
        <p className="max-w-3xl leading-relaxed text-emerald-950/75">
          <strong>
            {count(cases.length - report.open.length)} of {count(cases.length)}{" "}
            cases passed.
          </strong>{" "}
          These checks compare PGArbor with recorded PostgreSQL results. They
          cover the native engine and wire server. Browser SQL and upstream
          suites are measured separately.{" "}
          <Link className="underline" href="/docs/compatibility">
            Read the limits
          </Link>
          .
        </p>
        <Link
          className="mt-4 inline-flex font-semibold text-emerald-800"
          href="/migration-check/"
        >
          Check your own migration in the browser →
        </Link>
        <p className="mt-3 text-sm text-muted-foreground">
          {report.date} UTC · {report.platform} ·{" "}
          <a className="underline" href={repo + "/commit/" + report.revision}>
            {report.revision.slice(0, 9)}
          </a>
        </p>
        <section
          id="results"
          aria-label="Test results"
          className="mt-9 scroll-mt-5"
        >
          <Form
            key={term}
            action="/compatibility"
            className="flex items-center gap-2 rounded-xl border p-2 shadow-sm"
          >
            <Search className="ml-2 shrink-0 text-muted-foreground" size={18} />
            <input
              name="q"
              type="search"
              maxLength={100}
              defaultValue={term}
              aria-label="Search cases"
              placeholder="Try jsonb or arrays"
              className="min-w-0 grow px-1 py-2"
            />
            <input type="hidden" name="mode" value={selected} />
            <button className="cta" type="submit">
              Search
            </button>
          </Form>
          <nav
            aria-label="Filter cases"
            className="my-4 grid grid-cols-2 gap-2 sm:grid-cols-4"
          >
            {(["all", ...modes] as const).map((key) => (
              <Link
                key={key}
                prefetch={false}
                href={link(key)}
                aria-current={selected === key ? "page" : undefined}
                className="rounded-xl border p-3 text-sm aria-[current=page]:border-emerald-800 aria-[current=page]:bg-emerald-50 sm:p-5"
              >
                {labels[key]}
                <strong className="mt-1 block text-2xl tabular-nums">
                  {count(
                    key === "all"
                      ? matches.length
                      : matches.filter((c) => c.mode === key).length,
                  )}
                </strong>
              </Link>
            ))}
          </nav>
          <div className="mb-3 flex flex-wrap justify-between gap-2 text-sm text-muted-foreground">
            <span aria-live="polite">
              {count(filtered.length)} results · Page {current} of {pages}
            </span>
            {(term || selected !== "all") && (
              <Link href="/compatibility#results" className="underline">
                Clear filters
              </Link>
            )}
          </div>
          <ul className="divide-y border-y">
            {filtered
              .slice((current - 1) * size, current * size)
              .map(({ mode, path }) => {
                const [family, ...name] = path
                  .replace(/\.yaml$/, "")
                  .split("/");
                const open = mode === "open";
                return (
                  <li
                    key={path}
                    className="grid min-w-0 gap-2 py-4 md:grid-cols-[1fr_3fr_9rem]"
                  >
                    <span className="break-all font-mono text-xs text-muted-foreground">
                      {family}
                    </span>
                    <div className="min-w-0">
                      <a
                        href={
                          repo +
                          "/blob/" +
                          report.revision +
                          "/tests/cases/" +
                          path.split("/").map(encodeURIComponent).join("/")
                        }
                        className="font-medium [overflow-wrap:anywhere] hover:underline"
                      >
                        {name.join("/").replaceAll("-", " ")}{" "}
                        <ArrowUpRight className="inline" size={14} />
                      </a>
                      {open && (
                        <p className="mt-1 text-sm text-muted-foreground [overflow-wrap:anywhere]">
                          {issues[path] === "MISMATCH"
                            ? "Returned a different result from PostgreSQL."
                            : issues[path]}
                        </p>
                      )}
                    </div>
                    <span
                      className={
                        "flex items-start gap-2 text-sm " +
                        (open ? "text-amber-800" : "text-emerald-700")
                      }
                    >
                      {open ? (
                        <CircleDashed size={16} />
                      ) : (
                        <CheckCircle2 size={16} />
                      )}
                      {open
                        ? "Open"
                        : mode === "server"
                          ? "Wire pass"
                          : "Embedded pass"}
                    </span>
                  </li>
                );
              })}
          </ul>
          {!filtered.length && (
            <p className="py-8">
              No matching tests. Try a shorter name or clear the filters.
            </p>
          )}
          <nav aria-label="Result pages" className="mt-6 flex justify-between">
            {current > 1 ? (
              <Link className="underline" href={link(selected, current - 1)}>
                ← Previous
              </Link>
            ) : (
              <span />
            )}
            {current < pages && (
              <Link className="underline" href={link(selected, current + 1)}>
                Next →
              </Link>
            )}
          </nav>
        </section>
      </div>
    </Frame>
  );
}
