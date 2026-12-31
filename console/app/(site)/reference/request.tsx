// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import dynamic from "next/dynamic";
import Link from "next/link";
import { useEffect, useRef, useState } from "react";
import { Copy, Play } from "lucide-react";
import { Button } from "@/components/ui/button";
import { startWorker } from "@/lib/browser-engine";
import {
  examples,
  parseBindings,
  sdkSource,
  type Language,
} from "@/lib/sdk-source";
import type { Result } from "@/components/result-view";
import spec from "@/public/openapi.json";
const Editor = dynamic(() => import("@/components/editor"), { ssr: false });
const ResultView = dynamic(() => import("@/components/result-view"));
const schema = {};
const example =
  spec.paths["/api/free/sql"].post.requestBody.content["application/json"]
    .example;
const endpoint = spec.servers[0].url + "/api/free/sql";
type Mode = Language | "json" | "curl";
function request(sql: string, input: string, branch: string, mode: Mode) {
  if (
    !sql.trim() ||
    sql.length > 8192 ||
    !sql.isWellFormed() ||
    sql.includes("\0")
  )
    return { error: "Enter SQL up to 8,192 characters." };
  if (
    !new RegExp(spec.components.schemas.Query.properties.branch.pattern).test(
      branch,
    )
  )
    return {
      error:
        "Use a branch name up to 64 characters, starting with a letter, digit or underscore.",
    };
  try {
    const params = parseBindings(input);
    const body = JSON.stringify({ branch, sql, params });
    if (new TextEncoder().encode(body).length > 32768)
      return { error: "Shorten the request to 32,768 bytes or less." };
    const source =
      mode === "json"
        ? body
        : mode === "curl"
          ? [
              "printf 'Authorization: Bearer %s\\n' \"$PGARBOR_SQL_TOKEN\" |",
              "  curl --fail-with-body --silent --show-error -H @-",
              "  -H 'Content-Type: application/json'",
              "  --data-raw '" + body.replaceAll("'", "'\\''") + "'",
              "  " + endpoint,
            ].join(" " + String.fromCharCode(92) + "\n")
          : sdkSource(mode, branch, sql, params);
    return { params, source };
  } catch {
    return {
      error:
        'Use a JSON array of up to 128 strings or nulls. For example, ["41", null].',
    };
  }
}

export function RequestLab() {
  const [sql, edit] = useState(example.sql);
  const [input, bind] = useState(JSON.stringify(example.params));
  const [branch, target] = useState(example.branch);
  const [mode, choose] = useState<Mode>("json");
  const [result, show] = useState<Result[]>();
  const [error, fail] = useState("");
  const [busy, lock] = useState(false);
  const [message, report] = useState("");
  const active = useRef<Worker | null>(null);
  const timer = useRef<number | undefined>(undefined);
  const draft = request(sql, input, branch, mode);
  function stop() {
    active.current?.terminate();
    active.current = null;
    window.clearTimeout(timer.current);
  }
  useEffect(() => () => stop(), []);
  function clear() {
    stop();
    lock(false);
    show(undefined);
    fail("");
    report("");
  }
  function run() {
    if (!draft.source || busy) return;
    clear();
    lock(true);
    function finish(message: string, results?: Result[]) {
      stop();
      lock(false);
      fail(message);
      show(results);
    }
    try {
      const worker = (active.current = new Worker("/runtime/engine.js", {
        type: "module",
      }));
      worker.onmessage = ({ data }) => {
        if (worker === active.current) finish(data.error ?? "", data.results);
      };
      worker.onerror = () => {
        if (worker === active.current)
          finish("Unable to load the SQL engine. Reload and retry.");
      };
      timer.current = window.setTimeout(
        () => finish("Local run timed out. Simplify the query and retry."),
        30000,
      );
      startWorker(worker, { reference: true, sql, params: draft.params });
    } catch {
      finish("Could not start the SQL engine.");
    }
  }
  return (
    <section className="request-lab" aria-label="SQL request builder">
      <div>
        <div className="ref-heading">
          <b>SQL</b>
          <Button
            size="sm"
            variant="ghost"
            onClick={() => {
              clear();
              edit(example.sql);
              bind(JSON.stringify(example.params));
              target(example.branch);
              choose("json");
            }}
          >
            Reset example
          </Button>
        </div>
        <div className="request-editor">
          <Editor
            schema={schema}
            value={sql}
            onChange={(v) => {
              clear();
              edit(v);
            }}
            onRun={run}
          />
        </div>
        <div className="request-inputs">
          <label>
            Parameters · JSON
            <input
              value={input}
              spellCheck={false}
              onChange={(e) => {
                clear();
                bind(e.target.value);
              }}
              placeholder="Leave empty for a batch"
            />
          </label>
          <label>
            Server branch
            <input
              value={branch}
              maxLength={64}
              onChange={(e) => {
                clear();
                target(e.target.value);
              }}
            />
          </label>
        </div>
        <p>
          Run the full draft in a fresh, empty browser database. The branch
          applies to generated code only. Use sample values. Keep tokens and
          secrets out of this editor.
        </p>
        {draft.error && <p role="alert">{draft.error}</p>}
        <Button disabled={!draft.source} onClick={busy ? clear : run}>
          <Play />
          {busy ? "Cancel local run" : "Run locally"}
        </Button>
        {error && <p role="alert">{error}</p>}
        {result && (
          <div className="mt-3 min-w-0">
            <p role="status">Local execution · Changes discarded</p>
            {result.map((r, i) => (
              <div key={i} className="min-w-0 overflow-auto">
                <b>
                  {r.tag} · {r.total} rows
                </b>
                {r.columns.length > 0 && <ResultView result={r} />}
              </div>
            ))}
          </div>
        )}
      </div>
      <div className="request-source">
        <div className="ref-heading">
          <select
            aria-label="Request format"
            value={mode}
            onChange={(e) => {
              choose(e.target.value as Mode);
              report("");
            }}
          >
            <option value="json">JSON body</option>
            <option value="curl">cURL · Bash</option>
            {Object.entries(examples).map(([k, [name]]) => (
              <option key={k} value={k}>
                {name}
              </option>
            ))}
          </select>
          <Button
            size="sm"
            variant="secondary"
            disabled={!draft.source}
            onClick={async () => {
              try {
                await navigator.clipboard.writeText(draft.source!);
                report("Copied");
              } catch {
                report("Select and copy the code manually.");
              }
            }}
          >
            <Copy />
            Copy
          </Button>
        </div>
        <pre tabIndex={0}>
          <code>{draft.source ?? "Fix the request to generate code."}</code>
        </pre>
        {message && <p role="status">{message}</p>}
        <p>
          Run server examples against a saved branch with{" "}
          {mode === "vercel" ? (
            <Link href="/docs/cloud-sdks/#vercel-identity">
              Vercel identity
            </Link>
          ) : (
            <Link href="/docs/cloud-sdks/#get-a-token">PGARBOR_SQL_TOKEN</Link>
          )}
          . These examples discard writes. Local runs use no cloud requests.
        </p>
        <Link href="/docs/cloud-sdks/#install-from-github">
          Install a Cloud SDK →
        </Link>
      </div>
    </section>
  );
}
