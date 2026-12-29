#!/usr/bin/env python3
# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"""Create an isolated public Cargo workspace without changing the source checkout."""
import argparse
import re
import shutil
import subprocess
import tomllib
from pathlib import Path

from check_publish_readiness import Report, SEMVER_RE, check_crates, load_workspace

ROOT = Path(__file__).resolve().parents[1]
NOTICES = ("LICENSE", "LICENSE-MIT", "LICENSE-APACHE", "LICENSING.md", "THIRD_PARTY_NOTICES.md")


def replace_once(path, old, new=""):
    text = path.read_text()
    if text.count(old) != 1:
        raise ValueError(f"Review release transformation in {path}: expected one {old!r}")
    path.write_text(text.replace(old, new))


def locked_registry(path):
    return {(p["name"], p["version"], p["source"], p.get("checksum"))
            for p in tomllib.loads(path.read_text())["package"] if "source" in p}


def stage(dest):
    crates, ws = load_workspace(ROOT)
    ws = ws["workspace"]
    version = (ROOT / "packaging/VERSION").read_text().strip()
    if not SEMVER_RE.fullmatch(version):
        raise ValueError("Invalid packaging/VERSION")
    dev = ws["package"]["version"]
    if dev != version:
        raise ValueError("Align workspace.package.version and packaging/VERSION")
    dest.mkdir(parents=True)
    for name in ("Cargo.toml", "Cargo.lock"):
        shutil.copyfile(ROOT / name, dest / name)
    manifest = dest / "Cargo.toml"
    tracked = [Path(raw) for raw in subprocess.check_output(
        ["git", "ls-files", "-z", "--", "crates"], cwd=ROOT
    ).decode().split("\0") if raw]
    for name, crate in crates.items():
        rel = crate.path.relative_to(ROOT)
        if not crate.publish:
            replace_once(manifest, f'  "{rel}",\n')
            continue
        for path in tracked:
            if path.is_relative_to(rel):
                if (ROOT / path).is_symlink():
                    raise ValueError(f"Review symlink before packaging {path}")
                (dest / path).parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(ROOT / path, dest / path)
        for notice in NOTICES:
            shutil.copyfile(ROOT / notice, dest / rel / notice)
        replace_once(dest / rel / "Cargo.toml", "edition.workspace = true",
                     "edition.workspace = true\nrust-version.workspace = true")
    for name, dep in ws["dependencies"].items():
        if not isinstance(dep, dict) or "path" not in dep:
            continue
        if dep.get("version") != f"={version}":
            raise ValueError(f"Missing exact release version on {name}")
        if not crates[name].publish:
            replace_once(manifest, f'{name} = {{ version = "={version}", path = "{dep["path"]}" }}\n')

    # Regression hooks and their feature forwarding exist only in source builds.
    api = dest / "crates/pgarbor"
    cli = dest / "crates/pgarbor-cli"
    replace_once(api / "Cargo.toml", 'pgarbor-regress = { workspace = true, optional = true }\n')
    replace_once(api / "Cargo.toml", 'regress-library = ["dep:pgarbor-regress"]\n')
    replace_once(cli / "Cargo.toml", 'regress-library = ["pgarbor/regress-library"]\n')
    replace_once(api / "src/database.rs",
                 '        #[cfg(feature = "regress-library")]\n        pgarbor_regress::register();\n')
    assets = cli / "dashboard"
    assets.mkdir()
    module = cli / "src/cmd/dashboard.rs"
    for name in set(re.findall(r'asset!\("([\w.-]+)"\)', module.read_text())):
        shutil.copyfile(ROOT / "dashboard" / name, assets / name)
    replace_once(module, "../../../../dashboard/", "../../dashboard/")
    for filename in (*NOTICES, "rust-toolchain.toml"):
        shutil.copyfile(ROOT / filename, dest / filename)
    reference = Path("contracts/reference/pg18/pg_keywords.csv")
    (dest / reference).parent.mkdir(parents=True)
    shutil.copyfile(ROOT / reference, dest / reference)
    report = Report()
    order = check_crates(dest, report, strict_crates=True)
    if report.errors or set(order) != {name for name, c in crates.items() if c.publish}:
        raise ValueError(report.errors or "Publishable crate set changed")
    # Refresh local workspace entries only. Preserve every external pin.
    subprocess.run(["cargo", "metadata", "--offline", "--format-version=1"],
                   cwd=dest, stdout=subprocess.DEVNULL, check=True)
    if not locked_registry(dest / "Cargo.lock") <= locked_registry(ROOT / "Cargo.lock"):
        raise ValueError("Unexpected external dependency change")
    print(f"Staged {len(order)} crates for {version} in {dest}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("destination", type=Path)
    stage(parser.parse_args().destination.resolve())
