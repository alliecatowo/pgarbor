// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export const monitors = [
  {
    slug: "grafana",
    name: "Prometheus & Grafana",
    icon: "Activity",
    summary:
      "Run a local dashboard for SQL traffic, file capacity and backup health.",
    headline: "See which limit you’re approaching.",
    intro:
      "Prometheus reads project gauges once a minute. Grafana shows when a single connection runs out of requests even if your account has plenty left.",
    anchor: "connect-monitoring",
    asset: "dashboard.json",
    setup:
      "From a PGArbor checkout with Docker Compose and mise, follow the setup guide to set PGARBOR_METRICS_FILE to a private token file and GF_SECURITY_ADMIN_PASSWORD to a new local password.",
    command: "mise run cloud-monitor",
    verify:
      "Open http://127.0.0.1:3002/d/pgarbor-cloud and sign in as admin. Wait a minute, run a Cloud SQL query and compare the daily request count with Usage.",
    fix: "An empty compute p95 panel can mean no timed requests. Check the token’s last read in Activity. Use a dedicated collector token and allow a minute between scrapes.",
    stop: "Run mise run cloud-monitor down to stop the stack. Recreating it clears its in-memory history.",
  },
  {
    slug: "opentelemetry",
    name: "OpenTelemetry",
    icon: "ChartLine",
    summary:
      "Route project metrics to a TLS OTLP destination with your own collector.",
    headline: "Keep your existing metrics pipeline.",
    intro:
      "The Collector Contrib configuration reads PGArbor’s Prometheus endpoint and forwards gauges through OTLP gRPC. It carries metrics only. Application traces and logs stay in your existing pipeline.",
    anchor: "connect-monitoring",
    asset: "collector.yaml",
    setup:
      "Use the collector configuration linked above. Mount a dedicated token at /run/secrets/metrics_token and set PGARBOR_OTLP_ENDPOINT to your TLS gRPC destination. Configure any required destination authentication in your collector.",
    command: "otelcol-contrib --config ./collector.yaml",
    verify:
      "Confirm a recent token read in Activity. At the destination, look for pgarbor_cloud_requests_today and compare the value with Usage after the next scrape.",
    fix: "If reads succeed but no gauges arrive, inspect the exporter logs. Check TLS, the gRPC port and credentials. For HTTP 429 give each collector its own token and scrape once a minute.",
    stop: "Stop the collector or remove the PGArbor receiver and pipeline. Revoke the old monitoring token in Activity.",
  },
  {
    slug: "sentry",
    name: "Sentry",
    icon: "Webhook",
    summary:
      "Turn repeated failures and stalled backups into grouped Sentry issues.",
    headline: "Follow a failed backup into Sentry.",
    intro:
      "A local relay turns firing Alertmanager groups into issues. It sends a fixed message and rule identifier. SQL, metric values and project names stay out of the event.",
    anchor: "send-alerts-to-sentry",
    asset: "sentry-config.yml",
    setup:
      "Set up local monitoring first. Use a dedicated Sentry project to keep incidents separate. Follow the guide to set PGARBOR_SENTRY_DSN_FILE to a private DSN file. Run the isolated checks before enabling real delivery.",
    command: "mise run cloud-monitor check",
    verify:
      "When ready to send a real event, run mise run cloud-monitor sentry-test and find its event ID in Sentry. Then run mise run cloud-monitor sentry. This replaces any Slack or webhook route.",
    fix: "A successful shell test does not verify the relay container. Check docker logs pgarbor-cloud-sentry-1 for accepted event IDs. Check container network access if the shell works alone.",
    stop: "Run mise run cloud-monitor up to disable forwarding and keep local monitoring. Recreating the stack clears its sample history.",
  },
  {
    slug: "datadog",
    name: "Datadog",
    icon: "Activity",
    summary: "Send project gauges to Datadog US1 under a project alias.",
    headline: "Compare SQL usage with app traffic.",
    intro:
      "A dedicated collector forwards PGArbor gauges to Datadog US1 once per minute. The API key stays with the relay. Choose an alias that reveals nothing about the customer.",
    anchor: "send-metrics-to-datadog",
    asset: "datadog.yaml",
    setup:
      "Run the isolated check in a checkout with Docker Compose and mise. Then follow the guide to set a project alias, the US1 site and private files for a dedicated monitoring token and Datadog API key.",
    command: "mise run cloud-monitor datadog-check",
    verify:
      "Run mise run cloud-monitor datadog. Compare pgarbor_cloud_requests_today in Metrics Explorer with Usage. Set a missing-data alert on pgarbor_cloud_daily_limit.",
    fix: "If Activity shows a recent token read, check the relay destination, US1 key and alias. The first successful read only confirms the input side.",
    stop: "Keep the alias set and run mise run cloud-monitor datadog-stop. This relay runs independently of the Grafana stack.",
  },
  {
    slug: "slack",
    name: "Slack & webhooks",
    icon: "Webhook",
    summary:
      "Send firing and resolved alerts to a private channel or HTTPS receiver.",
    headline: "Give the on-call team a next step.",
    intro:
      "Route project alerts through your local Alertmanager. Use Slack for a private channel or the generic webhook for a service that accepts Alertmanager JSON.",
    anchor: "send-alerts-to-slack-or-a-webhook",
    asset: "slack-config.yml",
    setup:
      "Configure the local Grafana stack and follow the guide to store your incoming webhook URL in a private file. Set PGARBOR_ALERT_WEBHOOK_FILE to its absolute path. The isolated test uses disposable receivers.",
    command: "mise run cloud-monitor check",
    verify:
      "Choose one route. Run mise run cloud-monitor slack for Slack or mise run cloud-monitor webhook for generic JSON. Check both firing and resolved messages at your receiver. Switching replaces the previous route.",
    fix: "Check the file path and receiver format. Use a direct HTTPS destination because redirects are disabled. An isolated test does not send a message to your channel.",
    stop: "Run mise run cloud-monitor up to turn forwarding off. Revoke an unused webhook at its destination. Restarting clears local samples.",
  },
] as const;
