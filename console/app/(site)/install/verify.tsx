// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useRef, useState } from "react";
import { FileCheck2, FileWarning, LoaderCircle } from "lucide-react";
import { Input } from "@/components/ui/input";

export function Verify({ bytes, sha256 }: { bytes: number; sha256: string }) {
  const generation = useRef(0);
  const [state, setState] = useState<
    "idle" | "checking" | "match" | "different" | "unavailable"
  >("idle");
  async function check(file?: File) {
    const id = ++generation.current;
    if (!file) return setState("idle");
    if (file.size !== bytes) return setState("different");
    setState("checking");
    try {
      const digest = await crypto.subtle.digest(
        "SHA-256",
        await file.arrayBuffer(),
      );
      const hex = Array.from(new Uint8Array(digest), (b) =>
        b.toString(16).padStart(2, "0"),
      ).join("");
      if (id === generation.current)
        setState(hex === sha256 ? "match" : "different");
    } catch {
      if (id === generation.current) setState("unavailable");
    }
  }
  return (
    <div className="package-check">
      <label htmlFor="package-check">Verify your download</label>
      <p>
        Choose the downloaded file to compare its SHA-256 here. The file stays
        on this device.
      </p>
      <Input
        type="file"
        id="package-check"
        className="min-w-0"
        onChange={(event) => void check(event.target.files?.[0])}
      />
      <div role="status" data-state={state}>
        {state === "checking" && (
          <>
            <LoaderCircle className="animate-spin" /> Checking file…
          </>
        )}
        {state === "match" && (
          <>
            <FileCheck2 /> Checksum matches this release.
          </>
        )}
        {state === "different" && (
          <>
            <FileWarning /> File mismatch. Check the platform and download again
            before installing.
          </>
        )}
        {state === "unavailable" && (
          <>
            Couldn’t read the file. Check it with the terminal command instead.
          </>
        )}
      </div>
      <details>
        <summary>Expected SHA-256</summary>
        <code>{sha256}</code>
      </details>
    </div>
  );
}
