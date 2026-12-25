// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { execFileSync } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import {
  closeSync,
  fsyncSync,
  linkSync,
  openSync,
  lstatSync,
  readFileSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { dirname, isAbsolute, join } from "node:path";

const digest = (bytes) => createHash("sha256").update(bytes).digest("hex");

// A request identifies an image. Only the operator controls the destination,
// independently verified archive receipt and recipient public key.
export function projectRequest(path, output, receipt) {
  const recipient = process.env.PGARBOR_EXPORT_RECIPIENT;
  const directory = lstatSync(dirname(output));
  if (
    !isAbsolute(output) ||
    !output.endsWith(".pga.age") ||
    !directory.isDirectory() ||
    directory.mode & 0o077 ||
    directory.uid !== process.getuid() ||
    !/^age1[a-z0-9]{58,4096}$/.test(recipient ?? "") ||
    recipient === receipt.recipient ||
    lstatSync(path).size > 4096
  )
    throw Error();
  const request = JSON.parse(readFileSync(path, "utf8"));
  if (
    Object.keys(request).sort().join(",") !==
      "bytes,generation,organization,origin,project,started,team,version" ||
    request.version !== 1 ||
    typeof request.origin !== "string" ||
    !request.origin.startsWith("https://") ||
    request.origin !== receipt.origin ||
    request.started !== receipt.started ||
    ![request.team, request.organization].every(
      (id) => typeof id === "string" && id.length > 0 && id.length <= 256,
    ) ||
    typeof request.project !== "string" ||
    !/^[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/.test(request.project) ||
    ![0, 1, 2].includes(request.generation) ||
    !Number.isSafeInteger(request.bytes) ||
    request.bytes < 1 ||
    request.bytes > 4000000
  )
    throw Error();
  return { request, output, recipient };
}

export function sealProject(selection, rows, query, env) {
  const { request, recipient } = selection;
  const item = rows.find((row) => row.id === request.project);
  if (
    !item ||
    item.team !== request.team ||
    item.generation !== request.generation ||
    item.bytes !== request.bytes
  )
    throw Error();

  // Only the exact UUID matched in the verified inventory enters SQL.
  const record = JSON.parse(
    query(`
    SELECT json_build_object('organization', t."organizationId",
      'team', p.team, 'generation', p.generation, 'image', encode(p.image,'hex'))
    FROM public.pga_projects p JOIN public.team t ON t.id = p.team
    WHERE p.status='ready' AND p.id='${item.id}'::uuid`),
  );
  if (
    record.organization !== request.organization ||
    record.team !== item.team ||
    record.generation !== item.generation ||
    record.image.length !== 2 * item.bytes
  )
    throw Error();
  const bytes = Buffer.from(record.image, "hex");
  if (bytes.length !== item.bytes || digest(bytes) !== item.digest)
    throw Error();
  return execFileSync("age", ["-r", recipient], {
    env,
    input: bytes,
    stdio: "pipe",
    maxBuffer: 8 * 1024 * 1024,
  });
}

// Publish only after successful shutdown. A hard link refuses an existing
// destination and never exposes a partially written ciphertext.
export function publishProject(selection, encrypted) {
  const { output, request, recipient } = selection;
  const tmp = join(dirname(output), "." + randomUUID() + ".age");
  const fd = openSync(tmp, "wx", 0o600);
  try {
    try {
      writeFileSync(fd, encrypted);
      fsyncSync(fd);
    } finally {
      closeSync(fd);
    }
    linkSync(tmp, output);
  } finally {
    unlinkSync(tmp);
  }
  return {
    ...request,
    recipient,
    encryptedBytes: encrypted.length,
    encryptedSha256: digest(encrypted),
  };
}
