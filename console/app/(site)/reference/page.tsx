// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import spec from "@/public/openapi.json";
import { Frame } from "../frame";
import { Fields } from "./fields";
import { RequestLab } from "./request";
import "./reference.css";
export const metadata = {
  title: "Cloud API reference",
  description:
    "Run parameterized SQL locally and generate server requests for PGArbor Cloud. Browse fields, HTTP errors, project metrics and service status.",
  alternates: { canonical: "/reference/" },
};
export default function Reference() {
  return (
    <Frame>
      <div className="bound product-page api-ref">
        <p className="kicker">Developer reference · Cloud preview</p>
        <h1>
          Cloud <em>API</em>
        </h1>
        <p className="lede">
          Try a parameterized query, inspect the rows and copy the request into
          your backend.
        </p>
        <nav aria-label="API sections">
          <a href="#query">Try SQL</a>
          <a href="#fields">Fields and errors</a>
          <a href="#metrics">Metrics</a>
          <a href="#status">Status</a>
          <a href="/openapi.json" download>
            Download OpenAPI 3.1 ↓
          </a>
        </nav>
        <section id="query">
          <h2>
            <code>POST /api/free/sql</code>
          </h2>
          <RequestLab />
          <p>
            {spec.paths["/api/free/sql"].post.description}{" "}
            <Link href="/docs/cloud-sdks/#save-changes">
              Save with a revision check →
            </Link>
          </p>
        </section>
        <Fields />
        {(["/api/free/metrics", "/api/free/status"] as const).map((path) => {
          const operation = spec.paths[path].get;
          const metrics = path.endsWith("metrics");
          return (
            <section key={path} id={metrics ? "metrics" : "status"}>
              <h2>
                <code>GET {path}</code>
              </h2>
              <p>{operation.description}</p>
              <pre>
                <code>
                  {(metrics
                    ? `printf 'Authorization: Bearer %s\\n' "$PGARBOR_METRICS_TOKEN" | curl -H @- `
                    : "curl ") +
                    spec.servers[0].url +
                    path}
                </code>
              </pre>
              <dl>
                {Object.entries(operation.responses).map(([code, response]) => (
                  <div key={code}>
                    <dt>HTTP {code}</dt>
                    <dd>{response.description}</dd>
                  </div>
                ))}
              </dl>
              {metrics ? (
                <Link href="/docs/platform/#connect-monitoring">
                  Configure monitoring →
                </Link>
              ) : (
                <Link href="/status/">View live checks →</Link>
              )}
            </section>
          );
        })}
      </div>
    </Frame>
  );
}
