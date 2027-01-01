// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import {
  closeSync,
  openSync,
  readFileSync,
  statSync,
  fstatSync,
} from "node:fs";

// Hold the same descriptors a streaming response would use. A second build
// with identical inputs must publish distinct files and preserve old readers.
const files = [
  "public/runtime/demo/pkg/pgarbor_wasm_bg.wasm",
  "public/runtime/demo/pkg/pgarbor_wasm.js",
  "public/runtime/engine.js",
  "public/runtime/festival.js",
  "public/runtime/benchmark.js",
  "public/runtime/workflows.json",
  "public/console.png",
  "docs.json",
];
const readers = new Map();
try {
  for (const file of files) readers.set(file, openSync(file, "r"));
  execFileSync(process.execPath, ["scripts/runtime.mjs"]);
  for (const [file, fd] of readers) {
    assert.notEqual(
      fstatSync(fd, { bigint: true }).ino,
      statSync(file, { bigint: true }).ino,
      file,
    );
    assert.ok(readFileSync(fd).equals(readFileSync(file)), file);
  }
} finally {
  for (const fd of readers.values()) closeSync(fd);
}
console.log(
  "Runtime refresh preserved open readers for WASM, scripts, images and docs",
);
