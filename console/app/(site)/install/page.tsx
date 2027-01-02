// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import {
  Terminal,
  Package,
  Container,
  CodeXml,
  Download,
  ArrowRight,
  ExternalLink,
} from "lucide-react";
import { Frame, repo } from "../frame";
import { Snippet } from "../interactions";
import { Verify } from "./verify";
import { assets, tag } from "./release.json";
import "./install.css";

export const metadata = {
  title: "Install PGArbor",
  description:
    "Download the CLI, Python wheel, Node.js package, Rust workspace or Docker image. Verify the file in your browser and start a database branch.",
};
const options = [
  ["cli", "CLI", Terminal],
  ["node", "Node.js", Package],
  ["python", "Python", Package],
  ["docker", "Docker", Container],
  ["go", "Go", CodeXml],
  ["rust", "Rust", CodeXml],
] as const;
const release = repo + "/releases/download/" + tag;
type Query = Promise<Record<string, string | string[] | undefined>>;

export default async function Install({
  searchParams,
}: {
  searchParams: Query;
}) {
  const query = await searchParams;
  const [pkg, label] =
    options.find(([id]) => id === query.package) ?? options[0];
  const mac = query.platform === "mac";
  const buildCli = pkg === "rust" && query.use === "cli";
  const native = pkg === "cli" || pkg === "python" || pkg === "node";
  const asset = {
    cli: mac ? assets.mac : assets.linux,
    node: mac ? assets.macNode : assets.linuxNode,
    python: mac ? assets.macPython : assets.linuxPython,
    docker: assets.docker,
    go: null,
    rust: buildCli ? assets.rust : null,
  }[pkg];
  const file = asset?.name;
  const step = {
    cli: "Extract the CLI, C header and native library in a fresh directory. The dashboard also needs Node.js 22.12+ and npm.",
    python:
      "The wheel bundles the native library. Run these commands in a new directory with Python 3.9 or later.",
    node: "Use the bundled native library from your Node.js project. npm installs the Koffi dependency.",
    docker:
      "Linux x64 image for a local wire server. Export POSTGRES_PASSWORD first. The named volume keeps data across restarts.",
    go: "Install the matching CLI on your PATH first. Add the adapter to an existing Go 1.22+ module.",
    rust: buildCli
      ? "Build the CLI from the verified workspace. It includes all 15 PGArbor crates and the local dashboard. Use Rust 1.97, a C toolchain and CMake."
      : "Add PGArbor to an existing Cargo project using the release tag. Use Rust 1.97 or newer and a C toolchain.",
  }[pkg];
  const command = {
    cli: `tar -xzf ${file}\nexport PATH="$PWD/pgarbor:$PATH"\npgarbor init dev.pga\npgarbor branch create preview --db dev.pga`,
    python: `python3 -m venv .venv\n.venv/bin/python -m pip install ./${file}\n.venv/bin/python -c 'import pgarbor; print(pgarbor.version())'`,
    node: `npm install ./${file}\nnode -e 'console.log(require("pgarbor").version())'`,
    docker: `docker load -i ${file}\ndocker run --rm -e POSTGRES_PASSWORD \\\n  -p 127.0.0.1:5432:5432 -v pgarbor-data:/data \\\n  ghcr.io/alliecatowo/pgarbor:${tag}`,
    go: `go get github.com/alliecatowo/pgarbor/bindings/go@${tag}`,
    rust: buildCli
      ? `tar -xzf ${file}\ncargo install --locked --path pgarbor-${tag.slice(1)}/crates/pgarbor-cli\npgarbor version`
      : `cargo add pgarbor --git ${repo} --tag ${tag}`,
  }[pkg];
  const url = (id: string, platform = mac ? "mac" : "linux") =>
    "/install/?package=" + id + "&platform=" + platform;
  const guide = {
    cli: "quickstart",
    python: "embedding",
    node: "embedding",
    docker: "cli",
    go: "embedding",
    rust: buildCli ? "quickstart" : "embedding",
  }[pkg];
  return (
    <Frame>
      <div className="bound distribution">
        <div className="kicker">Local edition · {tag}</div>
        <h1>
          Install <em>PGArbor.</em>
        </h1>
        <p className="intro">
          Use disposable development data. Check the{" "}
          <a href={repo + "/blob/" + tag + "/LICENSING.md"}>
            Small Business license
          </a>{" "}
          before installing. For VS Code, Codex or Claude Code,{" "}
          <Link href="/agents/#downloads">
            download the editor tools and matching CLI
          </Link>
          .
        </p>
        <nav aria-label="Choose a package">
          {options.map(([id, name, Icon]) => (
            <Link
              key={id}
              href={url(id)}
              scroll={false}
              aria-current={pkg === id ? "page" : undefined}
            >
              <Icon />
              {name}
            </Link>
          ))}
        </nav>
        <div className="package-grid">
          <section>
            <h2>
              {label}
              {pkg === "cli"
                ? " and C library"
                : buildCli
                  ? " workspace"
                  : pkg === "docker"
                    ? " image"
                    : " SDK"}
            </h2>
            {pkg === "rust" && (
              <div
                className="platforms"
                role="group"
                aria-label="Choose a Cargo install"
              >
                <Link
                  href={url("rust")}
                  scroll={false}
                  aria-current={buildCli ? undefined : "true"}
                >
                  Embed engine
                </Link>
                <Link
                  href={url("rust") + "&use=cli"}
                  scroll={false}
                  aria-current={buildCli ? "true" : undefined}
                >
                  Build CLI
                </Link>
              </div>
            )}
            {native && (
              <div
                className="platforms"
                role="group"
                aria-label="Choose a platform"
              >
                <Link
                  href={url(pkg, "linux")}
                  scroll={false}
                  aria-current={!mac ? "true" : undefined}
                >
                  Linux · x64
                </Link>
                <Link
                  href={url(pkg, "mac")}
                  scroll={false}
                  aria-current={mac ? "true" : undefined}
                >
                  macOS · Apple Silicon
                </Link>
              </div>
            )}
            <p>{step}</p>
            {asset ? (
              <>
                <a href={release + "/" + file} className="cta">
                  <Download /> Download {buildCli ? "source" : label} ·{" "}
                  {(asset.bytes / 1048576).toFixed(1)} MiB
                </a>
                <code>{file}</code>
                <Verify key={file} bytes={asset.bytes} sha256={asset.sha256} />
              </>
            ) : (
              <a
                className="source"
                href={
                  repo +
                  "/tree/" +
                  tag +
                  (pkg === "go" ? "/bindings/go" : "/crates/pgarbor")
                }
              >
                View tagged source <ExternalLink />
              </a>
            )}
          </section>
          <section>
            <p className="kicker">
              {asset
                ? "From your download directory"
                : "From your project directory"}
            </p>
            <Snippet
              key={command}
              text={
                asset
                  ? `echo "${asset.sha256}  ${file}" | ${buildCli || (mac && native) ? "shasum -a 256" : "sha256sum"} -c - &&\n${command.replace(/(?<!\\)\n/g, " &&\n")}`
                  : command
              }
            />
            <p>
              {pkg === "cli"
                ? "The command creates dev.pga and a preview branch."
                : buildCli
                  ? "Run pgarbor dashboard start in your database directory. The dashboard also needs Node.js 22.12+ and npm."
                  : "Keep your CLI and language packages on the same release."}
            </p>
            <Link href={"/docs/" + guide + "/"} className="source">
              Continue to the guide <ArrowRight />
            </Link>
            <div className="references">
              <a href={repo + "/releases/tag/" + tag}>Release notes ↗</a>
              <a href={release + "/SHA256SUMS"}>All checksums ↗</a>
              <a href={repo + "/blob/" + tag + "/THIRD_PARTY_NOTICES.md"}>
                Third-party notices ↗
              </a>
              <Link href="/compatibility">SQL compatibility →</Link>
            </div>
          </section>
        </div>
      </div>
    </Frame>
  );
}
