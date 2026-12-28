// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// Runs only inside the disposable deployment package and the Next build.
import { createHash } from "node:crypto";
import { gzipSync, gunzipSync } from "node:zlib";
import { mkdirSync, readFileSync, unlinkSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../", import.meta.url));
const assets = [
  "public/runtime/demo/pkg/pgarbor_wasm_bg.wasm",
  "public/arbor.png",
];
const directory = "lib/packed-assets";
const digest = (bytes) => createHash("sha256").update(bytes).digest("hex");
const part = (id, index) => directory + "/" + id + "-" + index + ".txt";

function pack(path, id) {
  const bytes = readFileSync(path);
  const encoded = gzipSync(bytes).toString("base64");
  // Keep each independent upload below 512 KiB, including base64 overhead.
  const limit = 500000;
  let count = 0;
  for (let i = 0; i < encoded.length; i += limit)
    writeFileSync(part(id, count++), encoded.slice(i, i + limit));
  return { count, size: bytes.length, sha256: digest(bytes) };
}

function restore(manifest, write) {
  for (const [id, path] of assets.entries()) {
    const { count, size, sha256 } = manifest[id];
    const parts = Array.from({ length: count }, (_, i) =>
      readFileSync(part(id, i), "ascii"),
    );
    const bytes = gunzipSync(Buffer.from(parts.join(""), "base64"), {
      maxOutputLength: size,
    });
    if (bytes.length !== size || digest(bytes) !== sha256)
      throw Error("Deployment asset mismatch: " + path);
    if (write) writeFileSync(path, bytes);
  }
}

process.chdir(root);
const manifestPath = directory + "/manifest.json";
switch (process.argv[2]) {
  case "pack": {
    const pkg = JSON.parse(readFileSync("package.json", "utf8"));
    if (
      pkg.name !== "pgarbor-console" ||
      pkg.scripts.build !== "next build" ||
      !/\/target\/product-[a-zA-Z0-9]+\/$/.test(root)
    )
      throw Error("Expected a staged Next.js source package");
    mkdirSync(directory);
    const manifest = assets.map(pack);
    writeFileSync(manifestPath, JSON.stringify(manifest));
    restore(JSON.parse(readFileSync(manifestPath, "utf8")), false);
    pkg.scripts.build = "node lib/site-assets.mjs restore && next build";
    writeFileSync("package.json", JSON.stringify(pkg, null, 2) + "\n");
    for (const path of assets) unlinkSync(path);
    break;
  }
  case "restore":
    restore(JSON.parse(readFileSync(manifestPath, "utf8")), true);
    break;
  default:
    throw Error("Expected pack or restore");
}
