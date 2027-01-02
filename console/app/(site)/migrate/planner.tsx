// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import Link from "next/link";
import ColumnPicker from "../docs/column-picker";
import { Snippet } from "../interactions";

const sources = ["PostgreSQL", "SQLite"] as const;
const identifier = /^[a-zA-Z_][a-zA-Z_0-9]{0,62}$/;
export function Planner() {
  const [source, choose] = useState<(typeof sources)[number]>("PostgreSQL");
  const [service, setService] = useState("shop_dev");
  const [schema, setSchema] = useState("public");
  const [file, setFile] = useState("target/shop.sqlite");
  const [list, setList] = useState("customers, orders");
  const pg = source === "PostgreSQL";
  const tables = list.split(",").map((t) => t.trim());
  const valid =
    tables.length <= 8 &&
    new Set(tables).size === tables.length &&
    tables.every((t) => identifier.test(t));
  const ok = pg
    ? /^[a-zA-Z0-9_][a-zA-Z0-9_-]{0,62}$/.test(service) &&
      identifier.test(schema)
    : /^[a-zA-Z0-9_./][a-zA-Z0-9_./-]*$/.test(file);
  const command =
    "mise run import-" +
    (pg
      ? "postgres -- " + service + " --schema " + schema
      : "sqlite -- " + file) +
    " " +
    tables.join(" ");
  const field =
    "mt-2 w-full rounded-lg border border-emerald-900/25 p-3 font-mono text-sm";
  return (
    <section
      id="plan"
      aria-label="Snapshot planner"
      className="chapter-copy scroll-mt-24"
    >
      <div className="min-w-0">
        <h2>1. Choose a source</h2>
        <div className="directory-controls">
          {sources.map((s) => (
            <button
              key={s}
              aria-pressed={s === source}
              onClick={() => choose(s)}
            >
              {s}
            </button>
          ))}
        </div>
        <div className="grid min-w-0 grid-cols-1 gap-4">
          {pg ? (
            <>
              <label>
                Connection service
                <input
                  className={field}
                  value={service}
                  autoComplete="off"
                  onChange={(e) => setService(e.target.value)}
                />
              </label>
              <label>
                Schema
                <input
                  className={field}
                  value={schema}
                  onChange={(e) => setSchema(e.target.value)}
                />
              </label>
            </>
          ) : (
            <label>
              SQLite file path
              <input
                className={field}
                value={file}
                onChange={(e) => setFile(e.target.value)}
              />
            </label>
          )}
          <label>
            Tables, separated by commas
            <input
              className={field}
              value={list}
              onChange={(e) => setList(e.target.value)}
            />
          </label>
          <p>
            {pg
              ? "Use a named read-only service. Keep passwords and URLs out of this form."
              : "Enter a path on your machine, relative to the checkout or absolute."}{" "}
            <Link href={pg ? "/docs/postgres/" : "/docs/sqlite/"}>
              Read the {source} guide →
            </Link>
          </p>
        </div>
      </div>
      <div className="min-w-0">
        <h2>2. Inspect the columns</h2>
        {!ok || !valid ? (
          <p role="alert">
            {!ok
              ? pg
                ? "Enter a service name and a simple schema name."
                : "Use a simple path with letters, numbers, dots, slashes, underscores or hyphens."
              : "Enter 1–8 distinct table names using letters, numbers and underscores. Start with a letter or underscore. Limit each name to 63 characters."}
          </p>
        ) : (
          <>
            <p>
              Run these commands in a{" "}
              <Link href="/contribute/">PGArbor checkout</Link> with a trusted
              development dataset. Use a fresh directory for the metadata if
              columns.json already exists.
            </p>
            <Snippet
              key={command}
              language="sh"
              text={
                "mise run build &&\n(set -C; " +
                command +
                " --list-columns > columns.json)"
              }
            />
            <ColumnPicker
              key={"picker-" + command}
              plan={{ command, tables }}
            />
          </>
        )}
      </div>
    </section>
  );
}
