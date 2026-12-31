// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import spec from "@/public/openapi.json";
const schemas = spec.components.schemas;
const operation = spec.paths["/api/free/sql"].post;
const groups = [
  [
    "Request body",
    Object.entries(schemas.Query.properties).map(([k, v]) => [
      k,
      v.type,
      v.description,
    ]),
  ],
  [
    "Successful response",
    Object.entries(schemas.Reply.properties).map(([k, v]) => [
      k,
      v.type,
      "description" in v
        ? v.description
        : "Up to 16 statement results. Each includes columns, rows, total and tag. Rows contain strings or nulls. Up to 100 rows are returned per result.",
    ]),
  ],
  [
    "Response header",
    [
      [
        "X-PGArbor-Request-ID",
        "string",
        spec.components.headers.RequestId.description,
      ],
    ],
  ],
  [
    "HTTP responses",
    Object.entries(operation.responses).map(([k, v]) => [
      k,
      "HTTP",
      v.description,
    ]),
  ],
] as const;
export function Fields() {
  const [query, set] = useState("");
  const filtered = groups
    .map(([name, rows]) => ({
      name,
      rows: rows.filter((row) =>
        row.join(" ").toLowerCase().includes(query.trim().toLowerCase()),
      ),
    }))
    .filter((g) => g.rows.length);
  return (
    <section id="fields" aria-label="Cloud SQL reference">
      <div className="ref-heading">
        <h2>Cloud SQL reference</h2>
        <input
          type="search"
          aria-label="Filter SQL reference"
          value={query}
          placeholder="Find a field or HTTP code"
          onChange={(e) => set(e.target.value)}
        />
      </div>
      {!filtered.length && (
        <p role="status">No matching fields or responses.</p>
      )}
      {filtered.map((g) => (
        <div key={g.name}>
          <h3>{g.name}</h3>
          <dl>
            {g.rows.map(([name, type, detail]) => (
              <div key={name}>
                <dt>
                  <code>{name}</code> · {type}
                </dt>
                <dd>{detail}</dd>
              </div>
            ))}
          </dl>
        </div>
      ))}
    </section>
  );
}
