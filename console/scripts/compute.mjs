// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { execFile, execFileSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { createServer } from "node:http";

process.umask(0o077);
const image =
  "ghcr.io/alliecatowo/pgarbor@sha256:78eb20b0cee90b6bc59d9576106f36c2e891bdca0479bac21a8eac311fa61a5c";
const socket = process.env.PGARBOR_COMPUTE_SOCKET;
if (!socket || Buffer.byteLength(socket) > 100)
  throw Error("Choose a shorter stack directory");
try {
  execFileSync("docker", ["image", "inspect", image], { stdio: "ignore" });
} catch {
  execFileSync("docker", ["pull", "--platform", "linux/amd64", image], {
    stdio: "inherit",
    timeout: 120000,
  });
}

// Only the image length reaches argv. SQL follows the binary snapshot on stdin.
// No host directories, network, database credentials or writable root.
async function execute(input, size, signal) {
  signal.throwIfAborted();
  const name = "pgarbor-query-" + randomUUID();
  const args = [
    "run",
    "-i",
    "--rm",
    "--name",
    name,
    "--pull=never",
    "--platform",
    "linux/amd64",
    "--log-driver=none",
    "--no-healthcheck",
    // Do not inherit proxy settings from the Docker client profile.
    ...[
      "HTTP_PROXY",
      "HTTPS_PROXY",
      "ALL_PROXY",
      "NO_PROXY",
      "FTP_PROXY",
    ].flatMap((key) => ["--env", key + "=", "--env", key.toLowerCase() + "="]),
    "--network=none",
    "--read-only",
    "--cap-drop=ALL",
    "--security-opt=no-new-privileges",
    "--user=10001:10001",
    "--tmpfs",
    "/data:rw,noexec,nosuid,nodev,size=32m,uid=10001,gid=10001,mode=0700",
    "--memory=256m",
    "--memory-swap=256m",
    "--pids-limit=32",
    "--cpus=1",
    "--entrypoint",
    "/bin/sh",
    image,
    "-ec",
    'dd iflag=count_bytes,fullblock bs=65536 count="$1" of=work.pga status=none; test "$(stat -c %s work.pga)" = "$1"; exec timeout -s KILL 8 pgarbor --json exec work.pga',
    "preview",
    String(size),
  ];
  return new Promise((resolve, reject) => {
    // A disconnect can race Docker's container creation. Retry removal only
    // while this exact job is alive. Keep the slot until docker run exits.
    let finished = false;
    let retry;
    const stop = () => {
      execFile("docker", ["rm", "-f", name], { timeout: 2000 }, (error) => {
        if (error && !finished) retry = setTimeout(stop, 250);
      });
    };
    signal.addEventListener("abort", stop, { once: true });
    const child = execFile(
      "docker",
      args,
      {
        timeout: 15000,
        killSignal: "SIGKILL",
        maxBuffer: 256 * 1024,
        encoding: "utf8",
      },
      (error, stdout) => {
        finished = true;
        clearTimeout(retry);
        signal.removeEventListener("abort", stop);
        if (error && (error.killed || typeof error.code !== "number")) {
          execFile("docker", ["rm", "-f", name], { timeout: 5000 }, () =>
            reject(Error()),
          );
        } else if (!stdout) reject(Error());
        else resolve(stdout);
      },
    );
    child.stdin.on("error", () => {});
    child.stdin.end(input);
  });
}
let busy = false;
const server = createServer(async (req, res) => {
  const size = Number(req.headers["x-image-size"]);
  const total = Number(req.headers["content-length"]);
  if (
    req.method !== "POST" ||
    req.url !== "/" ||
    !Number.isInteger(size) ||
    size < 1 ||
    size > 4000000 ||
    !Number.isInteger(total) ||
    total <= size ||
    total > size + 16384
  ) {
    res.writeHead(400).end();
    return;
  }
  if (busy) {
    req.resume();
    res.writeHead(429).end();
    return;
  }
  busy = true;
  const controller = new AbortController();
  res.once("close", () => {
    if (!res.writableFinished) controller.abort();
  });
  try {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const input = Buffer.concat(chunks);
    if (input.length !== total) throw Error();
    const output = await execute(input, size, controller.signal);
    res.writeHead(200, { "Content-Type": "application/json" }).end(output);
  } catch {
    res.writeHead(503).end();
  } finally {
    busy = false;
  }
});
server.requestTimeout = 5000;
server.listen(socket);
process.on("SIGTERM", () => server.close());
