// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { Frame } from "../frame";
import Directory from "../directory";
export const metadata = {
  title: "Integrations",
  description:
    "Use PGArbor with app SDKs, identity providers, AI tools, CI and observability systems.",
  alternates: { canonical: "/integrations/" },
};
export default function Integrations() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">Integrations</p>
        <h1>
          Connect your <em>toolchain.</em>
        </h1>
        <p className="lede">
          Start with an SDK, set up a workflow or bring project health into your
          existing dashboards. Each guide explains where the connection runs and
          which credentials it needs.
        </p>
        <Directory
          label="Filter integrations"
          items={[
            [
              "Development",
              "Code",
              "Node.js, Python, Go & Rust",
              "Call Cloud SQL over HTTPS with a server token or Vercel workload identity.",
              "/docs/cloud-sdks/",
            ],
            [
              "Development",
              "Terminal",
              "AI agents & MCP",
              "Connect Codex, Claude Code, Cursor, VS Code or Windsurf to a local file and check a branch change.",
              "/agents/",
            ],
            [
              "Development",
              "Database",
              "PostgreSQL clients",
              "Run a local wire server and point psql at a selected branch. Check compatibility before using a driver.",
              "/docs/branching/#point-a-client-at-a-branch",
            ],
            [
              "Development",
              "Boxes",
              "Embedded libraries",
              "Open files from Rust, C, Python, Node or WebAssembly without a separate database server.",
              "/docs/embedding/",
            ],
            [
              "Delivery",
              "Workflow",
              "GitHub Actions",
              "Connect an approved workflow through OIDC for SQL checks, previews or scheduled backups.",
              "/docs/platform/#connect-github-actions",
            ],
            [
              "Delivery",
              "Cloud",
              "Vercel",
              "Authorize a production workload or a specific preview deployment without a stored SQL token.",
              "/docs/platform/#connect-vercel-without-a-stored-token",
            ],
            [
              "Delivery",
              "ShieldCheck",
              "Workplace OIDC",
              "Ask the operator to register your organization’s provider, then sign in with a separate work profile.",
              "/docs/platform/#organization-sign-in",
            ],
            [
              "Monitoring",
              "Activity",
              "Prometheus & Grafana",
              "Scrape project gauges and launch a local dashboard with alert rules using Docker Compose.",
              "/docs/platform/#connect-monitoring",
            ],
            [
              "Monitoring",
              "ChartLine",
              "OpenTelemetry",
              "Forward metrics through a collector you run to your own OTLP destination.",
              "/docs/platform/#connect-monitoring",
            ],
            [
              "Monitoring",
              "Webhook",
              "Sentry",
              "Route project health alerts from Alertmanager through a self-hosted relay.",
              "/docs/platform/#send-alerts-to-sentry",
            ],
            [
              "Monitoring",
              "Activity",
              "Datadog",
              "Run the collector configuration for the US1 OTLP endpoint with an anonymous project alias.",
              "/docs/platform/#send-metrics-to-datadog",
            ],
            [
              "Monitoring",
              "Webhook",
              "Slack & webhooks",
              "Route firing and resolved alerts from your local monitoring stack.",
              "/docs/platform/#send-alerts-to-slack-or-a-webhook",
            ],
            [
              "Analytics",
              "Database",
              "Databricks",
              "Load a usage export into your own workspace to analyze daily requests and storage.",
              "/docs/platform/#export-usage-to-databricks",
            ],
          ]}
        />
      </div>
    </Frame>
  );
}
