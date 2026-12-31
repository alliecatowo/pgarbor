// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { Download, BookOpen } from "lucide-react";
import { download } from "@/lib/age-files";
import { format, readArchive, type Entry } from "@/lib/query-archive";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

export default function LocalLibrary({
  choose,
  disabled,
}: {
  choose: (entry?: Entry) => void;
  disabled: boolean;
}) {
  const [backup, file] = useState<File>();
  const [key, identity] = useState<File>();
  const [queries, setQueries] = useState<Entry[]>([]);
  const [selected, select] = useState<Entry>();
  const [filter, search] = useState("");
  const [busy, lock] = useState(false);
  const [error, fail] = useState("");
  const hits = queries.filter((q) =>
    [q.title, q.statement].some((s) =>
      s.toLowerCase().includes(filter.toLowerCase().trim()),
    ),
  );
  function pick(q?: Entry) {
    select(q);
    choose(q);
  }
  function reset() {
    pick();
    setQueries([]);
    search("");
    fail("");
  }
  async function open() {
    if (!backup || !key || busy) return;
    reset();
    lock(true);
    try {
      const entries = await readArchive(backup, key);
      setQueries(entries);
      pick(entries[0]);
    } catch (e) {
      fail(e instanceof Error ? e.message : "Could not open this library.");
    } finally {
      lock(false);
    }
  }
  return (
    <details className="mb-4 min-w-0 rounded-lg border p-3 text-sm">
      <summary className="cursor-pointer font-medium">
        <BookOpen className="inline mr-2" size={16} />
        Recover saved queries
      </summary>
      <div className="mt-3 grid min-w-0 grid-cols-1 gap-3">
        <p>
          Open a trusted .json.age library and its matching key. You can inspect
          SQL without a database. Nothing runs automatically.
        </p>
        <label>
          Encrypted query library
          <Input
            type="file"
            accept=".age"
            disabled={busy || disabled}
            onChange={(e) => {
              reset();
              file(e.target.files?.[0]);
            }}
          />
        </label>
        <label>
          Library recovery key
          <Input
            type="file"
            disabled={busy || disabled}
            onChange={(e) => {
              reset();
              identity(e.target.files?.[0]);
            }}
          />
        </label>
        <Button
          disabled={!backup || !key || busy || disabled}
          onClick={() => void open()}
        >
          {busy ? "Opening…" : "Open library locally"}
        </Button>
        {error && (
          <p role="alert" className="text-destructive break-words">
            {error}
          </p>
        )}
        {queries.length > 0 && (
          <>
            <Input
              aria-label="Search recovered queries"
              placeholder="Search titles and SQL"
              autoComplete="off"
              spellCheck={false}
              value={filter}
              onChange={(e) => {
                search(e.target.value);
                pick();
              }}
            />
            <p role="status">
              {hits.length} of {queries.length} saved queries
            </p>
            <div className="grid min-w-0 grid-cols-1 gap-1 max-h-44 overflow-auto">
              {hits.map((q) => (
                <button
                  className="rounded border text-left p-2 break-all hover:bg-muted aria-pressed:border-emerald-600 aria-pressed:bg-emerald-50"
                  key={q.title}
                  aria-pressed={q === selected}
                  onClick={() => pick(q)}
                >
                  {q.title}
                </button>
              ))}
            </div>
            {selected && (
              <>
                <pre className="max-h-52 overflow-auto rounded bg-slate-950 p-3 text-xs text-white">
                  {selected.statement}
                </pre>
                <p>
                  To try this statement, open a database below and choose{" "}
                  <b>Query backup locally</b> → <b>Load selected query</b>.
                </p>
              </>
            )}
            <p className="text-muted-foreground">
              Downloads are unencrypted and can include private data. Store them
              securely.
            </p>
            <div className="flex flex-wrap gap-2">
              {selected && (
                <Button
                  size="sm"
                  variant="outline"
                  onClick={() =>
                    download(
                      "recovered-query.sql",
                      new Blob([selected.statement], {
                        type: "text/plain;charset=utf-8",
                      }),
                    )
                  }
                >
                  <Download />
                  Download selected SQL
                </Button>
              )}
              <Button
                size="sm"
                variant="outline"
                onClick={() =>
                  download(
                    "recovered-queries.json",
                    new Blob([JSON.stringify({ format, queries }, null, 2)], {
                      type: "application/json",
                    }),
                  )
                }
              >
                <Download />
                Download all as JSON
              </Button>
            </div>
          </>
        )}
      </div>
    </details>
  );
}
