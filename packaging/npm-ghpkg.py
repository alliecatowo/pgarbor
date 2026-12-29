#!/usr/bin/env python3
"""Stage scoped GitHub Packages npm manifests without mutating tracked files.

Prepares:
  - @<scope>/pgarbor      from bindings/node/
  - @<scope>/pgarbor-wasm from a wasm-bindgen output directory (--wasm-dir)

Every staged package strips `"private": true`, injects the target version, and
sets `publishConfig.registry` to `https://npm.pkg.github.com`.
"""

from __future__ import annotations

import argparse
import json
import re
import shutil
import sys
import tempfile
import tomllib
from pathlib import Path

DEFAULT_SCOPE = "@alliecatowo"
DEFAULT_REGISTRY = "https://npm.pkg.github.com"
DEFAULT_REPO_URL = "https://github.com/alliecatowo/pgarbor.git"
LICENSE_FILES = ("LICENSE", "LICENSE-MIT", "LICENSE-APACHE", "LICENSING.md", "THIRD_PARTY_NOTICES.md")
SEMVER_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$")
SCOPE_RE = re.compile(r"^@[a-z0-9][a-z0-9._-]*$")


def validate_scope(scope: str) -> str:
    if not SCOPE_RE.fullmatch(scope):
        raise ValueError(f"Invalid npm scope {scope!r} (expected e.g. '@alliecatowo')")
    return scope


def validate_version(version: str) -> str:
    version = version.strip()
    if not SEMVER_RE.fullmatch(version):
        raise ValueError(f"Invalid semver version {version!r}")
    return version


def copy_licenses(root: Path, dest: Path) -> None:
    for name in LICENSE_FILES:
        src = root / name
        shutil.copy2(src, dest / name)


def build_node_manifest(
    src_manifest: dict,
    *,
    scope: str,
    version: str,
    registry: str,
    os_name: str | None = None,
    cpu_arch: str | None = None,
) -> dict:
    manifest = dict(src_manifest)
    manifest["name"] = f"{scope}/pgarbor"
    manifest["version"] = version
    manifest.pop("private", None)
    manifest.pop("scripts", None)

    publish_config = dict(manifest.get("publishConfig") or {})
    publish_config["registry"] = registry
    manifest["publishConfig"] = publish_config

    if os_name:
        manifest["os"] = [os_name]
    if cpu_arch:
        manifest["cpu"] = [cpu_arch]

    repo = manifest.get("repository")
    if isinstance(repo, dict):
        repo = dict(repo)
        repo.setdefault("type", "git")
        repo.setdefault("url", DEFAULT_REPO_URL)
        manifest["repository"] = repo
    elif not repo:
        manifest["repository"] = {
            "type": "git",
            "url": DEFAULT_REPO_URL,
            "directory": "bindings/node",
        }

    manifest["files"] = [
        "index.js",
        "index.d.ts",
        "*.so",
        "*.dylib",
        "LICENSE*",
        "LICENSING.md",
        "THIRD_PARTY_NOTICES.md",
    ]
    return manifest


def build_wasm_manifest(
    wasm_cargo_toml: dict,
    *,
    scope: str,
    version: str,
    registry: str,
    wasm_basename: str = "pgarbor_wasm",
) -> dict:
    pkg = wasm_cargo_toml.get("package") or {}
    description = pkg.get("description") or "In-memory PGArbor compiled to WebAssembly"
    license_id = pkg.get("license")
    if not isinstance(license_id, str):
        license_id = "PolyForm-Small-Business-1.0.0"

    return {
        "name": f"{scope}/pgarbor-wasm",
        "version": version,
        "description": description,
        "license": license_id,
        "repository": {
            "type": "git",
            "url": DEFAULT_REPO_URL,
            "directory": "crates/pgarbor-wasm",
        },
        "publishConfig": {
            "registry": registry,
        },
        "type": "module",
        "main": f"./{wasm_basename}.js",
        "module": f"./{wasm_basename}.js",
        "types": f"./{wasm_basename}.d.ts",
        "exports": {
            ".": {
                "types": f"./{wasm_basename}.d.ts",
                "import": f"./{wasm_basename}.js",
            },
            f"./{wasm_basename}_bg.wasm": f"./{wasm_basename}_bg.wasm",
        },
        "files": [
            f"{wasm_basename}.js",
            f"{wasm_basename}.d.ts",
            f"{wasm_basename}_bg.wasm",
            f"{wasm_basename}_bg.wasm.d.ts",
            "LICENSE*",
            "LICENSING.md",
            "THIRD_PARTY_NOTICES.md",
        ],
    }


def stage_node_package(
    root: Path,
    out_dir: Path,
    *,
    scope: str,
    version: str,
    registry: str,
    native_lib: Path | None = None,
    os_name: str | None = None,
    cpu_arch: str | None = None,
) -> Path:
    src_dir = root / "bindings/node"
    src_pkg_path = src_dir / "package.json"
    if not src_pkg_path.is_file():
        raise FileNotFoundError(f"Missing node manifest: {src_pkg_path}")

    dest = out_dir / "pgarbor"
    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True, exist_ok=True)

    for filename in ("index.js", "index.d.ts"):
        src_file = src_dir / filename
        if not src_file.is_file():
            raise FileNotFoundError(f"Missing node binding file: {src_file}")
        shutil.copy2(src_file, dest / filename)

    if native_lib is not None:
        if not native_lib.is_file():
            raise FileNotFoundError(f"Missing native library: {native_lib}")
        shutil.copy2(native_lib, dest / native_lib.name)

    copy_licenses(root, dest)

    src_manifest = json.loads(src_pkg_path.read_text(encoding="utf-8"))
    staged_manifest = build_node_manifest(
        src_manifest,
        scope=scope,
        version=version,
        registry=registry,
        os_name=os_name,
        cpu_arch=cpu_arch,
    )
    (dest / "package.json").write_text(
        json.dumps(staged_manifest, indent=2) + "\n",
        encoding="utf-8",
    )
    return dest


def stage_wasm_package(
    root: Path,
    out_dir: Path,
    wasm_dir: Path,
    *,
    scope: str,
    version: str,
    registry: str,
    wasm_basename: str = "pgarbor_wasm",
) -> Path:
    cargo_path = root / "crates/pgarbor-wasm/Cargo.toml"
    if not cargo_path.is_file():
        raise FileNotFoundError(f"Missing wasm Cargo.toml: {cargo_path}")
    if not wasm_dir.is_dir():
        raise FileNotFoundError(f"Missing wasm output directory: {wasm_dir}")

    required = [
        f"{wasm_basename}.js",
        f"{wasm_basename}.d.ts",
        f"{wasm_basename}_bg.wasm",
    ]
    optional = [f"{wasm_basename}_bg.wasm.d.ts"]

    dest = out_dir / "pgarbor-wasm"
    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True, exist_ok=True)

    for filename in required:
        src_file = wasm_dir / filename
        if not src_file.is_file():
            raise FileNotFoundError(f"Missing wasm artifact: {src_file}")
        shutil.copy2(src_file, dest / filename)

    for filename in optional:
        src_file = wasm_dir / filename
        if src_file.is_file():
            shutil.copy2(src_file, dest / filename)

    copy_licenses(root, dest)

    cargo_data = tomllib.loads(cargo_path.read_text(encoding="utf-8"))
    staged_manifest = build_wasm_manifest(
        cargo_data,
        scope=scope,
        version=version,
        registry=registry,
        wasm_basename=wasm_basename,
    )
    (dest / "package.json").write_text(
        json.dumps(staged_manifest, indent=2) + "\n",
        encoding="utf-8",
    )
    return dest


def self_test() -> None:
    root = Path(__file__).resolve().parents[1]
    node_src_path = root / "bindings/node/package.json"
    node_src_before = node_src_path.read_bytes()

    test_version = "0.2.3-pre-alpha.9"
    with tempfile.TemporaryDirectory() as tmp:
        tmp_path = Path(tmp)
        fake_lib = tmp_path / "libpgarbor_ffi.so"
        fake_lib.write_bytes(b"fake-so")

        fake_wasm_dir = tmp_path / "wasm-pkg"
        fake_wasm_dir.mkdir()
        (fake_wasm_dir / "pgarbor_wasm.js").write_text("export default function init() {}\n", encoding="utf-8")
        (fake_wasm_dir / "pgarbor_wasm.d.ts").write_text("export default function init(): Promise<void>;\n", encoding="utf-8")
        (fake_wasm_dir / "pgarbor_wasm_bg.wasm").write_bytes(b"\x00asm\x01\x00\x00\x00")
        (fake_wasm_dir / "pgarbor_wasm_bg.wasm.d.ts").write_text("export const memory: WebAssembly.Memory;\n", encoding="utf-8")

        out_dir = tmp_path / "staged"
        node_dest = stage_node_package(
            root,
            out_dir,
            scope=DEFAULT_SCOPE,
            version=test_version,
            registry=DEFAULT_REGISTRY,
            native_lib=fake_lib,
            os_name="linux",
            cpu_arch="x64",
        )
        wasm_dest = stage_wasm_package(
            root,
            out_dir,
            fake_wasm_dir,
            scope=DEFAULT_SCOPE,
            version=test_version,
            registry=DEFAULT_REGISTRY,
        )

        node_pkg = json.loads((node_dest / "package.json").read_text(encoding="utf-8"))
        assert node_pkg["name"] == "@alliecatowo/pgarbor"
        assert node_pkg["version"] == test_version
        assert "private" not in node_pkg
        assert "scripts" not in node_pkg
        assert node_pkg["publishConfig"]["registry"] == DEFAULT_REGISTRY
        assert node_pkg["os"] == ["linux"]
        assert node_pkg["cpu"] == ["x64"]
        assert (node_dest / "libpgarbor_ffi.so").is_file()
        assert (node_dest / "index.js").is_file()
        assert (node_dest / "index.d.ts").is_file()
        assert (node_dest / "LICENSING.md").is_file()

        wasm_pkg = json.loads((wasm_dest / "package.json").read_text(encoding="utf-8"))
        assert wasm_pkg["name"] == "@alliecatowo/pgarbor-wasm"
        assert wasm_pkg["version"] == test_version
        assert wasm_pkg["publishConfig"]["registry"] == DEFAULT_REGISTRY
        assert wasm_pkg["type"] == "module"
        assert wasm_pkg["exports"]["."]["import"] == "./pgarbor_wasm.js"
        assert (wasm_dest / "pgarbor_wasm.js").is_file()
        assert (wasm_dest / "pgarbor_wasm.d.ts").is_file()
        assert (wasm_dest / "pgarbor_wasm_bg.wasm").is_file()
        assert (wasm_dest / "pgarbor_wasm_bg.wasm.d.ts").is_file()
        assert (wasm_dest / "LICENSING.md").is_file()

        # Verify invalid scope and version are rejected.
        for bad_scope in ("alliecatowo", "@Upper", ""):
            try:
                validate_scope(bad_scope)
            except ValueError:
                pass
            else:
                raise AssertionError(f"Expected ValueError for scope {bad_scope!r}")

        for bad_ver in ("v0.1.0", "not-semver", ""):
            try:
                validate_version(bad_ver)
            except ValueError:
                pass
            else:
                raise AssertionError(f"Expected ValueError for version {bad_ver!r}")

    assert node_src_path.read_bytes() == node_src_before, "Source package.json was mutated!"
    print("packaging/npm-ghpkg.py self-test PASSED")


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Stage scoped npm packages for GitHub Packages without mutating tracked files.",
    )
    parser.add_argument("--self-test", action="store_true", help="Run hermetic self-tests and exit.")
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[1], help="Repository root.")
    parser.add_argument("--out-dir", type=Path, default=Path("dist/ghpkg"), help="Staging output directory.")
    parser.add_argument("--scope", default=DEFAULT_SCOPE, help=f"npm scope (default: {DEFAULT_SCOPE}).")
    parser.add_argument("--registry", default=DEFAULT_REGISTRY, help=f"Target registry URL (default: {DEFAULT_REGISTRY}).")
    parser.add_argument("--version", dest="version", help="Package version (defaults to packaging/VERSION).")
    parser.add_argument("--native-lib", type=Path, help="Optional path to libpgarbor_ffi.{so,dylib} to bundle.")
    parser.add_argument("--os", dest="os_name", help="Optional npm os constraint (e.g. linux, darwin).")
    parser.add_argument("--cpu", dest="cpu_arch", help="Optional npm cpu constraint (e.g. x64, arm64).")
    parser.add_argument("--wasm-dir", type=Path, help="Directory containing wasm-bindgen output (pgarbor_wasm.*).")
    parser.add_argument("--wasm-basename", default="pgarbor_wasm", help="wasm-bindgen output basename.")
    parser.add_argument("--node-only", action="store_true", help="Stage only the Node binding package.")
    parser.add_argument("--wasm-only", action="store_true", help="Stage only the WASM package.")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    if args.self_test:
        self_test()
        return 0

    if args.node_only and args.wasm_only:
        print("error: --node-only and --wasm-only are mutually exclusive", file=sys.stderr)
        return 2

    try:
        root = args.root.resolve()
        scope = validate_scope(args.scope)
        raw_version = args.version if args.version else (root / "packaging/VERSION").read_text(encoding="utf-8")
        version = validate_version(raw_version)
        out_dir = args.out_dir.resolve()
        out_dir.mkdir(parents=True, exist_ok=True)

        staged: list[Path] = []
        if not args.wasm_only:
            staged.append(
                stage_node_package(
                    root,
                    out_dir,
                    scope=scope,
                    version=version,
                    registry=args.registry,
                    native_lib=args.native_lib.resolve() if args.native_lib else None,
                    os_name=args.os_name,
                    cpu_arch=args.cpu_arch,
                )
            )
        if not args.node_only:
            if args.wasm_dir is None:
                if args.wasm_only:
                    print("error: --wasm-dir is required with --wasm-only", file=sys.stderr)
                    return 2
                print("info: --wasm-dir not provided; skipping @.../pgarbor-wasm staging")
            else:
                staged.append(
                    stage_wasm_package(
                        root,
                        out_dir,
                        args.wasm_dir.resolve(),
                        scope=scope,
                        version=version,
                        registry=args.registry,
                        wasm_basename=args.wasm_basename,
                    )
                )
    except (FileNotFoundError, ValueError, json.JSONDecodeError, tomllib.TOMLDecodeError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    for path in staged:
        print(f"staged {path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
