#!/usr/bin/env python3
# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"""Install from the generated .crate files with no PGArbor registry or checkout paths."""
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tomllib
from pathlib import Path

from stage_crates import NOTICES, ROOT, load_workspace, locked_registry


def check(work: Path):
    source = work / "source"
    packages = work / "build/package"
    version = (ROOT / "packaging/VERSION").read_text().strip()
    crates, _ = load_workspace(ROOT)
    public = sorted(k for k, v in crates.items() if v.publish)
    expected = [f"{name}-{version}.crate" for name in public]
    if set(expected) != {p.name for p in packages.glob("*.crate")}:
        raise ValueError("Unexpected Cargo archive set")

    test = work / "test"
    test.mkdir()
    output = work / "dist"
    output.mkdir()
    for name, filename in zip(public, expected):
        with tarfile.open(packages / filename) as archive:
            archive.extractall(test, filter="data")
        folder = test / filename.removesuffix(".crate")
        data = tomllib.loads((folder / "Cargo.toml").read_text())
        pkg = data["package"]
        if (pkg["name"], pkg["version"], pkg["license"]) != (name, version, "PolyForm-Small-Business-1.0.0"):
            raise ValueError(f"Bad package metadata in {name}")
        if "regress-library" in data.get("features", {}) or "pgarbor-regress" in data.get("dependencies", {}):
            raise ValueError(f"Private regression dependency in {name}")
        for notice in NOTICES:
            if (folder / notice).read_bytes() != (ROOT / notice).read_bytes():
                raise ValueError(f"Incorrect {notice} in {name}")
        shutil.copyfile(packages / filename, output / filename)

    # Use Cargo's normalized manifests, with local overrides only for the
    # unpublished archives. A fresh consumer binds the same version as the CLI.
    patches = "".join(f'{name} = {{path = "{name}-{version}"}}\n' for name in public)
    (test / "Cargo.toml").write_text(
        '[workspace]\nresolver = "3"\nmembers = ["pgarbor-*", "consumer"]\n[patch.crates-io]\n' + patches)
    shutil.copyfile(source / "Cargo.lock", test / "Cargo.lock")
    app = test / "consumer"
    (app / "src").mkdir(parents=True)
    (app / "Cargo.toml").write_text(
        '[package]\nname = "consumer"\nversion = "0.0.0"\nedition = "2024"\n[dependencies]\n'
        f'pgarbor = "={version}"\n')
    (app / "src/main.rs").write_text("""use pgarbor::{Database, SessionOptions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query("CREATE TABLE trees(id int); INSERT INTO trees VALUES(1)")?;
    db.create_branch("review", "main")?;
    let mut review = db.session("review", SessionOptions::default())?;
    review.simple_query("DELETE FROM trees")?;
    assert_eq!(review.simple_query("SELECT * FROM trees")?[0].result.rows().len(), 0);
    assert_eq!(s.simple_query("SELECT * FROM trees")?[0].result.rows().len(), 1);
    Ok(())
}
""")
    env = {**os.environ, "CARGO_TARGET_DIR": str(work / "build"), "CARGO_PROFILE_DEV_DEBUG": "0"}
    def run(*cmd, **kw):
        return subprocess.run(cmd, cwd=test, env=env, check=True, **kw)

    metadata = json.loads(run("cargo", "metadata", "--offline", "--format-version=1", stdout=subprocess.PIPE).stdout)
    if not locked_registry(test / "Cargo.lock") <= locked_registry(source / "Cargo.lock"):
        raise ValueError("Archive build drifted from the staged dependency lock")
    for pkg in metadata["packages"]:
        if pkg["name"] in public and not Path(pkg["manifest_path"]).is_relative_to(test):
            raise ValueError("Resolved PGArbor outside the archive set")
    run("cargo", "install", "--path", f"pgarbor-cli-{version}", "--debug", "--frozen", "--root", "installed")
    cli = str(test / "installed/bin/pgarbor")
    run(cli, "init", "orchard.pga")
    result = run(cli, "exec", "orchard.pga", "-c", "SELECT 6*7 AS answer", capture_output=True, text=True)
    if "42" not in result.stdout:
        raise ValueError("Installed CLI query failed")
    run("cargo", "build", "--frozen", "--workspace")
    run(str(work / "build/debug/consumer"))
    with tarfile.open(output / f"pgarbor-source-{version}.tar.gz", "w:gz") as bundle:
        bundle.add(source, arcname=f"pgarbor-{version}")
    lines = [f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.name}\n" for p in sorted(output.iterdir())]
    (output / "SHA256SUMS").write_text("".join(lines))
    print(f"Verified {len(public)} archives, installed CLI SQL and embedded branch isolation. Output in {output}")


if __name__ == "__main__":
    check(Path(sys.argv[1]).resolve())
