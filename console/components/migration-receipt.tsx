// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { FileCheck2 } from "lucide-react";
import { Button } from "./ui/button";
import { Input } from "./ui/input";
export type Receipt = {
  preview: string;
  revision: number;
  branch: string;
  imageSha256: string;
  inputSha256: string;
  bytes: number;
  files: ({ sha256: string } & (
    | { repository: string; pr: number; commit: string; path: string }
    | { repository?: undefined }
  ))[];
};

export function MigrationReceipt({
  receipt,
  owner = false,
}: {
  receipt: Receipt;
  owner?: boolean;
}) {
  const [message, report] = useState("");
  const [checking, lock] = useState(false);
  async function verify(file: File) {
    lock(true);
    report("");
    try {
      const hash =
        file.size === receipt.bytes
          ? Array.from(
              new Uint8Array(
                await crypto.subtle.digest("SHA-256", await file.arrayBuffer()),
              ),
              (n) => n.toString(16).padStart(2, "0"),
            ).join("")
          : "";
      report(
        hash === receipt.imageSha256
          ? "File matches this revision."
          : "File differs from this revision.",
      );
    } catch {
      report("Could not read this file. Try again.");
    } finally {
      lock(false);
    }
  }
  function download() {
    const link = document.createElement("a");
    link.download =
      "preview-" + receipt.preview + "-r" + receipt.revision + ".json";
    link.href = URL.createObjectURL(
      new Blob([JSON.stringify(receipt, null, 2) + "\n"], {
        type: "application/json",
      }),
    );
    link.click();
    setTimeout(() => URL.revokeObjectURL(link.href), 30000);
  }
  return (
    <details className="min-w-0 rounded-lg border p-3 text-sm">
      <summary className="cursor-pointer break-all font-medium">
        Migration receipt · {receipt.branch} · r{receipt.revision}
      </summary>
      <div className="mt-3 grid min-w-0 grid-cols-1 gap-3">
        <p>
          Last saved batch in execution order. Checksums cover the SQL text and
          the full database file.
        </p>
        <ol className="grid min-w-0 gap-2">
          {receipt.files.map((file, i) => (
            <li key={i} className="min-w-0 break-all">
              {i + 1}.{" "}
              {file.repository ? (
                <a
                  className="underline"
                  target="_blank"
                  rel="noreferrer"
                  href={
                    "https://github.com/" +
                    file.repository +
                    "/blob/" +
                    file.commit +
                    "/" +
                    file.path.split("/").map(encodeURIComponent).join("/")
                  }
                >
                  {file.repository} #{file.pr} · {file.path} @{" "}
                  {file.commit.slice(0, 12)}
                </a>
              ) : (
                "Unlinked SQL"
              )}
              <code className="block text-xs text-muted-foreground">
                {file.sha256}
              </code>
            </li>
          ))}
        </ol>
        <div>
          Database SHA-256 · {receipt.bytes.toLocaleString()} bytes
          <code className="block break-all text-xs">{receipt.imageSha256}</code>
        </div>
        <Button size="sm" variant="outline" onClick={download}>
          <FileCheck2 />
          Export receipt
        </Button>
        {owner && (
          <label className="grid min-w-0 gap-1">
            Check a downloaded .pga locally
            <Input
              type="file"
              accept=".pga"
              disabled={checking}
              onChange={(e) => {
                const file = e.target.files?.[0];
                if (file) void verify(file);
                e.target.value = "";
              }}
            />
          </label>
        )}
        {message && <p aria-live="polite">{message}</p>}
      </div>
    </details>
  );
}
