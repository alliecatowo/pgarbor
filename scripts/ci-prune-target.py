#!/usr/bin/env python3
"""Prune stale Cargo target artifacts before saving CI caches.

Reads JSONL output produced by `cargo build --message-format=json-render-diagnostics`
(or `cargo clippy --message-format=json-render-diagnostics`), extracts active 16-hex
hashes for library/rlib/rmeta/proc-macro/build-script artifacts, and deletes:
  - `incremental/`
  - linked executables in `deps/` (no library/metadata extension)
  - `*.a` staticlibs in `deps/`
  - stale hashed files/dirs in `deps/`, `build/`, and `.fingerprint/` whose trailing
    16-hex hash is not in the active hash set (only when active hashes were found).

Stdlib-only Python 3.
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import shutil
import tempfile

HASH_RE = re.compile(r"-([0-9a-f]{16})(?:\.|$)")
KEEP_EXTS = frozenset({".rlib", ".rmeta", ".so", ".dylib", ".dll", ".o", ".d", ".wasm"})
DROP_EXTS = frozenset({".a", ".pdb", ".exe"})
KEEP_KINDS = frozenset({"lib", "rlib", "dylib", "cdylib", "proc-macro", "custom-build"})


def dir_size_bytes(path: Path) -> int:
    total = 0
    if not path.exists():
        return 0
    for p in path.rglob("*"):
        if p.is_file() and not p.is_symlink():
            try:
                total += p.stat().st_size
            except OSError:
                pass
    return total


def extract_hash(name: str) -> str | None:
    m = HASH_RE.search(name)
    return m.group(1) if m else None


def collect_active_hashes(artifacts_json: Path | None) -> set[str]:
    hashes: set[str] = set()
    if artifacts_json is None or not artifacts_json.is_file():
        return hashes
    with artifacts_json.open("r", encoding="utf-8", errors="replace") as fh:
        for line in fh:
            line = line.strip()
            if not line.startswith("{"):
                continue
            try:
                msg = json.loads(line)
            except ValueError:
                continue
            reason = msg.get("reason")
            if reason == "compiler-artifact":
                target = msg.get("target") or {}
                kinds = set(target.get("kind") or ())
                filenames = msg.get("filenames") or []
                for fn in filenames:
                    p = Path(fn)
                    if p.suffix in DROP_EXTS:
                        continue
                    if p.suffix in KEEP_EXTS or (kinds & KEEP_KINDS):
                        for candidate in (p.name, p.parent.name):
                            h = extract_hash(candidate)
                            if h:
                                hashes.add(h)
            elif reason == "build-script-executed":
                out_dir = msg.get("out_dir")
                if out_dir:
                    parent_name = Path(out_dir).parent.name
                    h = extract_hash(parent_name)
                    if h:
                        hashes.add(h)
    return hashes


def prune_target_dir(target_dir: Path, active_hashes: set[str]) -> tuple[int, int]:
    before = dir_size_bytes(target_dir)
    if not target_dir.is_dir():
        return before, before

    # 1. Always drop incremental caches in CI.
    inc = target_dir / "incremental"
    if inc.is_dir():
        shutil.rmtree(inc, ignore_errors=True)

    # 2. Prune deps/: drop executables, staticlibs, and stale hashes.
    deps = target_dir / "deps"
    if deps.is_dir():
        for entry in list(deps.iterdir()):
            if not entry.is_file() and not entry.is_symlink():
                continue
            name = entry.name
            suffix = entry.suffix
            if suffix in DROP_EXTS or suffix not in KEEP_EXTS:
                entry.unlink(missing_ok=True)
                continue
            if active_hashes:
                h = extract_hash(name)
                if h and h not in active_hashes:
                    entry.unlink(missing_ok=True)

    # 3. Prune stale build/ and .fingerprint/ dirs only when active hashes are known.
    if active_hashes:
        for sub in ("build", ".fingerprint"):
            d = target_dir / sub
            if not d.is_dir():
                continue
            for entry in list(d.iterdir()):
                h = extract_hash(entry.name)
                if h and h not in active_hashes:
                    if entry.is_dir() and not entry.is_symlink():
                        shutil.rmtree(entry, ignore_errors=True)
                    else:
                        entry.unlink(missing_ok=True)

    after = dir_size_bytes(target_dir)
    return before, after


def selftest() -> None:
    with tempfile.TemporaryDirectory() as td:
        tdir = Path(td) / "target" / "ci-test"
        deps = tdir / "deps"
        build = tdir / "build"
        fp = tdir / ".fingerprint"
        inc = tdir / "incremental"
        for d in (deps, build / "pkg-aaaaaaaaaaaaaaaa", build / "pkg-bbbbbbbbbbbbbbbb",
                  build / "pkg-cccccccccccccccc", fp / "pkg-aaaaaaaaaaaaaaaa",
                  fp / "pkg-bbbbbbbbbbbbbbbb", fp / "pkg-cccccccccccccccc", inc / "x"):
            d.mkdir(parents=True, exist_ok=True)
        keep_rlib = deps / "libpkg-aaaaaaaaaaaaaaaa.rlib"
        stale_rlib = deps / "libpkg-bbbbbbbbbbbbbbbb.rlib"
        test_bin = deps / "pkg-aaaaaaaaaaaaaaaa"
        staticlib = deps / "libpkg-aaaaaaaaaaaaaaaa.a"
        build_script = build / "pkg-cccccccccccccccc" / "build-script-build"
        for f in (keep_rlib, stale_rlib, test_bin, staticlib, build_script, inc / "x" / "blob"):
            f.write_bytes(b"x" * 1024)
        art = Path(td) / "artifacts.jsonl"
        art.write_text(
            json.dumps({
                "reason": "compiler-artifact",
                "target": {"kind": ["lib"]},
                "filenames": [str(keep_rlib), str(staticlib)],
            }) + "\n"
            + json.dumps({
                "reason": "compiler-artifact",
                "target": {"kind": ["custom-build"]},
                "filenames": [str(build_script)],
            }) + "\n"
            + json.dumps({
                "reason": "build-script-executed",
                "out_dir": str(build / "pkg-aaaaaaaaaaaaaaaa" / "out"),
            }) + "\n",
            encoding="utf-8",
        )
        hashes = collect_active_hashes(art)
        assert hashes == {"aaaaaaaaaaaaaaaa", "cccccccccccccccc"}, hashes
        before, after = prune_target_dir(tdir, hashes)
        assert keep_rlib.exists()
        assert not stale_rlib.exists()
        assert not test_bin.exists()
        assert not staticlib.exists()
        assert not inc.exists()
        assert (build / "pkg-aaaaaaaaaaaaaaaa").exists()
        assert not (build / "pkg-bbbbbbbbbbbbbbbb").exists()
        assert build_script.exists()
        assert (fp / "pkg-aaaaaaaaaaaaaaaa").exists()
        assert not (fp / "pkg-bbbbbbbbbbbbbbbb").exists()
        assert (fp / "pkg-cccccccccccccccc").exists()
        assert after < before
    print("ci-prune-target selftest OK")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--target-dir", action="append", type=Path, default=[],
                    help="Cargo profile target dir to prune (repeatable)")
    ap.add_argument("--artifacts-json", type=Path, default=None,
                    help="JSONL output from cargo --message-format=json-render-diagnostics")
    ap.add_argument("--selftest", action="store_true")
    args = ap.parse_args()
    if args.selftest:
        selftest()
        return 0
    if not args.target_dir:
        ap.error("at least one --target-dir is required")
    active = collect_active_hashes(args.artifacts_json)
    print(f"ci-prune-target: {len(active)} active artifact hash(es)")
    for td in args.target_dir:
        before, after = prune_target_dir(td, active)
        print(f"  {td}: {before / (1024 * 1024):.1f} MiB -> {after / (1024 * 1024):.1f} MiB")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
