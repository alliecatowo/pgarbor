// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { expect } from "@playwright/test";
import { execFileSync } from "node:child_process";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { mkdtempSync, rmSync, readFileSync } from "node:fs";

export async function pasteRepository(field, text) {
  await field.evaluate((input, value) => {
    const clipboardData = new DataTransfer();
    clipboardData.setData("text/plain", value);
    input.dispatchEvent(
      new ClipboardEvent("paste", {
        bubbles: true,
        cancelable: true,
        clipboardData,
      }),
    );
  }, text);
}

function source(path) {
  return readFileSync(
    new URL(
      path.endsWith("/pgarbor-health.yml")
        ? "../runtime/pgarbor-health.yml"
        : "../../" + path,
      import.meta.url,
    ),
    "utf8",
  );
}
export async function checkPatch(page, region, files) {
  const [file] = await Promise.all([
    page.waitForEvent("download"),
    region.getByRole("button", { name: "Download Git patch" }).click(),
  ]);
  expect(file.suggestedFilename()).toBe(
    "pgarbor-" + files.join("-") + ".patch",
  );
  const patch = readFileSync(await file.path(), "utf8");
  await file.delete();
  const parts = patch.split(/^diff --git /m);
  expect(parts.shift()).toBe("");
  expect(parts).toHaveLength(files.length);
  for (const key of files) {
    const path = ".github/workflows/pgarbor-" + key + ".yml";
    const [header, mode, from, to, hunk, ...lines] = parts.shift().split("\n");
    expect(header).toBe("a/" + path + " b/" + path);
    expect(mode).toBe("new file mode 100644");
    expect(from).toBe("--- /dev/null");
    expect(to).toBe("+++ b/" + path);
    expect(lines.pop()).toBe("");
    expect(hunk).toBe("@@ -0,0 +1," + lines.length + " @@");
    expect(lines.every((line) => line.startsWith("+"))).toBe(true);
    const installed = lines.map((line) => line.slice(1) + "\n").join("");
    expect(installed).toBe(source(path));
  }

  const cwd = mkdtempSync(join(tmpdir(), "pgarbor-patch-"));
  try {
    const git = (...args) =>
      execFileSync("git", ["apply", ...args], {
        cwd,
        input: patch,
        stdio: ["pipe", "pipe", "pipe"],
      });
    git("--check");
    git();
    for (const key of files) {
      const path = ".github/workflows/pgarbor-" + key + ".yml";
      expect(readFileSync(join(cwd, path), "utf8")).toBe(source(path));
    }
    expect(() => git("--check")).toThrow();
  } finally {
    rmSync(cwd, { recursive: true, force: true });
  }
}
