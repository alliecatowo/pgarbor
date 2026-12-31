// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import plans from "@/lib/plans.json";

const metrics = {
  members: "Organization members",
  projects: "Projects",
  previews: "Concurrent previews",
  compute_hours: "Monthly compute hours",
  storage_gb: "Storage (GB)",
  egress_gb: "Monthly outbound (GB)",
  retention_days: "Backup days",
};
type Metric = keyof typeof metrics;
const keys = Object.keys(metrics) as Metric[];
export function estimate(text: string) {
  const value = JSON.parse(text);
  if (
    value.version !== 1 ||
    value.proposed !== true ||
    value.currency !== "USD" ||
    !["year", "month"].includes(value.term)
  )
    throw Error();
  const rows = keys.map((key) => {
    const amount = value.requirements[key];
    if (
      !Number.isFinite(amount) ||
      amount < (key === "members" ? 1 : 0) ||
      amount > Number.MAX_SAFE_INTEGER ||
      (["members", "projects", "previews", "retention_days"].includes(key) &&
        !Number.isInteger(amount))
    )
      throw Error();
    return { key, amount, label: metrics[key] };
  });
  const fits = (plan: typeof plans.team) =>
    rows.every((r) => r.amount <= plan[r.key]);
  const plan = fits(plans.builder)
    ? "builder"
    : fits(plans.team)
      ? "team"
      : null;
  const annual = value.term === "year";
  const summary = plan
    ? (plan === "team" ? "Team" : "Builder") +
      " proposal · $" +
      (annual ? plans[plan].year : plans[plan].month * 12) / 100 +
      " for 12 months, billed " +
      (annual ? "annually" : "monthly")
    : "Above both proposed plans";
  const gaps = rows
    .filter((r) => r.amount > plans.team[r.key])
    .map(
      (r) =>
        r.label +
        " · " +
        r.amount +
        " requested, " +
        plans.team[r.key] +
        " proposed",
    );
  return { summary, gaps, rows };
}
export const requirements = [
  {
    title: "Pull request databases",
    status: "Try now",
    detail:
      "Connect up to three repositories. Open two simultaneous copies with synthetic data. Check that closing one PR retires only its own copy.",
    path: "/docs/platform/#connect-multiple-repositories",
  },
  {
    title: "Team review and approval",
    status: "Try now",
    detail:
      "Invite a reviewer. Require approval for the exact commit in a GitHub check, then verify that a new commit invalidates it.",
    path: "/docs/platform/#check-approved-migrations",
  },
  {
    title: "Workload identity",
    status: "Try now",
    detail:
      "Pin a Vercel grant to one preview deployment. Verify that a different deployment cannot use it.",
    path: "/docs/platform/#connect-vercel-without-a-stored-token",
  },
  {
    title: "Monitoring and alerting",
    status: "Try now",
    detail:
      "Connect monitoring to a test project. Route a sample alert to an isolated channel and check that it resolves.",
    path: "/docs/platform/#connect-monitoring",
  },
  {
    title: "Encrypted recovery",
    status: "Try now",
    detail:
      "Download an encrypted backup, compare its manifest and restore into a private preview. Query a known record on each branch.",
    path: "/docs/platform/#restore-a-backup-to-a-private-preview",
  },
  {
    title: "Organization SSO",
    status: "Needs setup",
    detail:
      "Confirm provider availability with the operator. Test an invited work profile before enforcing organization-wide SSO for team members.",
    path: "/docs/platform/#require-sso-for-teams",
  },
  {
    title: "Separate software terms",
    status: "Needs agreement",
    detail:
      "Review the applicable license for your deployment. Resolve any separate software rights before installing covered code.",
    path: "https://github.com/alliecatowo/pgarbor/blob/main/LICENSING.md",
  },
  {
    title: "Production workloads",
    status: "Blocked",
    detail:
      "Keep production data on your current database. The free preview runs short HTTPS batches on development files up to 1 MiB.",
    path: "/cloud/",
  },
  {
    title: "Guaranteed uptime or recovery",
    status: "Blocked",
    detail:
      "Review the public checks for operational evidence. The preview offers no contractual uptime or recovery targets.",
    path: "/status/",
  },
  {
    title: "Persistent Postgres connections",
    status: "Blocked",
    detail:
      "The hosted preview has no persistent Postgres endpoint. Evaluate your client against the local wire server separately.",
    path: "/docs/quickstart/#open-a-shell-or-serve-it",
  },
] as const;
