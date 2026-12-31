// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import highlight from "highlight.js/lib/core";
import sql from "highlight.js/lib/languages/sql";
import { ArrowUpRight, Download, GitBranch } from "lucide-react";
import { starters } from "@/lib/starters";
import { Frame } from "../frame";
import { Gallery } from "./gallery";
import "./templates.css";

highlight.registerLanguage("sql", sql);
export const metadata = {
  title: "SQL starter databases",
  description:
    "Explore subscriptions, build history and stock reservations on your own database branch. Download each SQL fixture or try it in the browser.",
  alternates: { canonical: "/templates/" },
};

function Code({ text }: { text: string }) {
  return (
    <pre>
      <code
        dangerouslySetInnerHTML={{
          __html: highlight.highlight(text, { language: "sql" }).value,
        }}
      />
    </pre>
  );
}

export default function Templates() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">Starter databases</p>
        <h1>
          Pick a problem. <em>Branch the data.</em>
        </h1>
        <p className="lede">
          Open a working database in a fresh tab. Each example starts on{" "}
          <code>preview</code> with the original rows on <code>main</code>. Try
          it in the browser or create a private project with a free account.
        </p>
        <Gallery
          panels={Object.fromEntries(
            starters.map((item) => [
              item.id,
              <div key={item.id} className="starter-panel">
                <div>
                  <div className="starter-tables">
                    {item.tables.map((name) => (
                      <code key={name}>{name}</code>
                    ))}
                  </div>
                  <h2>{item.question}</h2>
                  <p>{item.description}</p>
                  <p>
                    In <b>Examples</b>, choose <b>{item.action}</b> and run the
                    SQL once. Switch to <code>main</code> and run{" "}
                    <b>Baseline query</b> to compare.
                  </p>
                  <a
                    className="cta"
                    target="_blank"
                    rel="noopener"
                    href={"/demo?template=" + item.id}
                  >
                    Open playground <ArrowUpRight size={17} />
                  </a>
                  <a
                    className="starter-download"
                    href={"/console?template=" + item.id}
                  >
                    Create free cloud project <ArrowUpRight size={16} />
                  </a>
                  <a
                    className="starter-download"
                    href={
                      "data:text/plain;charset=utf-8," +
                      encodeURIComponent(item.seed + "\n\n" + item.query + "\n")
                    }
                    download={item.id + ".sql"}
                  >
                    <Download size={16} /> Download SQL
                  </a>
                </div>
                <div className="starter-sql">
                  <div>
                    <GitBranch size={15} />
                    preview <span>Baseline query</span>
                  </div>
                  <Code text={item.query} />
                  <details>
                    <summary>Schema and sample rows</summary>
                    <Code text={item.seed} />
                  </details>
                  <details>
                    <summary>{item.action}</summary>
                    <Code text={item.change} />
                  </details>
                </div>
              </div>,
            ]),
          )}
        />
      </div>
    </Frame>
  );
}
