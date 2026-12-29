#!/usr/bin/env python3
"""Compute Nx-style affected Rust crates and CI lanes for PGArbor.

Uses `cargo metadata --no-deps --format-version 1` and
`git diff --no-renames --name-only <base> <head>` to compute the reverse
transitive closure across normal, dev, and build dependencies.

Stdlib-only Python 3.
"""
from __future__ import annotations

import argparse
from collections import deque
import json
from pathlib import Path
import shutil
import subprocess
import sys
from typing import Any


ROOT_FULL_WORKSPACE_FILES = frozenset({
    "Cargo.toml",
    "Cargo.lock",
    "clippy.toml",
    "rust-toolchain.toml",
    "mise.toml",
    ".github/workflows/ci.yml",
    ".mise/tasks/test",
    ".config/nextest.toml",
    "scripts/ci-affected.py",
    "scripts/ci-prune-target.py",
    "scripts/check_code_health.py",
    "scripts/code_health_baseline.json",
})

ROOT_FULL_WORKSPACE_PREFIXES = (
    ".cargo/",
    "contracts/reference/",
    "include/",
)


def _norm_path(path: str) -> str:
    path = path.replace("\\", "/").strip()
    while path.startswith("./"):
        path = path[2:]
    return path.lstrip("/")


def _is_doc_file(path: str) -> bool:
    if path.startswith("docs/"):
        return True
    if path.startswith("contracts/") and not path.startswith("contracts/reference/"):
        return path.endswith(".md")
    if "/" not in path and path.endswith(".md"):
        return True
    if path in ("LICENSE", "LICENSE.md", "LICENSE.txt"):
        return True
    return False


def is_full_workspace_trigger(path: str) -> bool:
    norm = _norm_path(path)
    if norm in ROOT_FULL_WORKSPACE_FILES:
        return True
    return any(norm.startswith(prefix) for prefix in ROOT_FULL_WORKSPACE_PREFIXES)


def load_workspace_graph(repo_root: Path) -> tuple[dict[str, str], dict[str, set[str]]]:
    """Return (crate_dir_to_name, reverse_dep_graph) from cargo metadata.

    `reverse_dep_graph[dep]` contains every workspace crate that depends on
    `dep` via normal, dev, or build dependencies.
    """
    proc = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=repo_root,
        check=True,
        capture_output=True,
        text=True,
    )
    metadata = json.loads(proc.stdout)
    return parse_workspace_metadata(metadata, repo_root)


def parse_workspace_metadata(
    metadata: dict[str, Any],
    repo_root: Path | None = None,
) -> tuple[dict[str, str], dict[str, set[str]]]:
    """Parse `cargo metadata --no-deps --format-version 1` JSON."""
    packages = metadata.get("packages", [])
    ws_members = set(metadata.get("workspace_members", []))
    if ws_members:
        ws_packages = [p for p in packages if p["id"] in ws_members]
    else:
        ws_packages = list(packages)

    root_resolved = repo_root.resolve() if repo_root is not None else None
    ws_root_raw = metadata.get("workspace_root")
    ws_root_resolved = Path(ws_root_raw).resolve() if ws_root_raw else root_resolved

    ws_names = {p["name"] for p in ws_packages}
    dir_to_name: dict[str, str] = {}
    reverse_deps: dict[str, set[str]] = {name: set() for name in ws_names}

    for pkg in ws_packages:
        name = pkg["name"]
        manifest_path = Path(pkg["manifest_path"])
        pkg_dir = manifest_path.parent
        rel_dir: str | None = None
        for base in (ws_root_resolved, root_resolved):
            if base is not None:
                try:
                    rel_dir = _norm_path(pkg_dir.resolve().relative_to(base).as_posix())
                    break
                except ValueError:
                    pass
        if rel_dir is None:
            # Fallback for synthetic metadata dicts using relative paths.
            rel_dir = _norm_path(pkg_dir.as_posix())
        dir_to_name[rel_dir.rstrip("/") + "/"] = name

        for dep in pkg.get("dependencies", []):
            dep_name = dep.get("name")
            if not dep_name or dep_name not in ws_names:
                continue
            # Local workspace dependencies have source == None (or path set).
            if dep.get("source") is not None and not dep.get("path"):
                continue
            kind = dep.get("kind")
            if kind in (None, "normal", "dev", "build"):
                reverse_deps.setdefault(dep_name, set()).add(name)

    return dir_to_name, reverse_deps


def reverse_closure(seeds: set[str], reverse_deps: dict[str, set[str]]) -> list[str]:
    visited = set(seeds)
    queue = deque(seeds)
    while queue:
        cur = queue.popleft()
        for dependent in reverse_deps.get(cur, ()):
            if dependent not in visited:
                visited.add(dependent)
                queue.append(dependent)
    return sorted(visited)


def _match_crate(path: str, dir_to_name: dict[str, str]) -> str | None:
    # Match longest directory prefix in case crates are nested.
    best_dir = ""
    best_name: str | None = None
    for pkg_dir, pkg_name in dir_to_name.items():
        if path.startswith(pkg_dir) and len(pkg_dir) > len(best_dir):
            best_dir = pkg_dir
            best_name = pkg_name
    return best_name


def compute_affected(
    changed_files: list[str],
    dir_to_name: dict[str, str],
    reverse_deps: dict[str, set[str]],
    *,
    force_all: bool = False,
) -> dict[str, Any]:
    all_crates = sorted(set(dir_to_name.values()) | set(reverse_deps.keys()))
    norm_files = sorted({_norm_path(f) for f in changed_files if f and f.strip()})

    full_workspace = force_all or any(is_full_workspace_trigger(f) for f in norm_files)
    if full_workspace:
        return {
            "full_workspace": True,
            "changed_files": norm_files,
            "affected_crates": all_crates,
            "nextest_flags": "--workspace",
            "run_engine": True,
            "run_wasm": True,
            "run_ffi": True,
            "run_dashboard": True,
            "run_harness": True,
            "run_corpus": True,
            "run_platform": True,
            "affected_corpus_families": [],
        }

    seed_crates: set[str] = set()
    run_wasm = False
    run_ffi = False
    run_dashboard = False
    run_harness = False
    run_corpus = False
    run_platform = False
    corpus_families: set[str] = set()

    for path in norm_files:
        if _is_doc_file(path):
            continue

        crate = _match_crate(path, dir_to_name)
        if crate is not None:
            seed_crates.add(crate)
            continue

        if path.startswith("demo/"):
            run_wasm = True
            run_platform = True
        elif path.startswith("bindings/python/") or path.startswith("bindings/node/"):
            run_ffi = True
        elif (
            path.startswith("bindings/go/")
            or path.startswith("cloud/")
            or path.startswith("console/")
            or path.startswith("editors/vscode/")
            or path.startswith("packaging/")
            or path.startswith("plugins/pgarbor/")
            or path.startswith("scripts/")
            or path.startswith("tools/pgarbor-pg-host/")
            or path.startswith("site/content/docs/")
            or path in ("site/static/engine.js", "site/static/festival.js")
            or path in (".mise/tasks/platform", ".mise/tasks/stack", ".mise/tasks/wire-tls")
        ):
            run_platform = True
        elif path.startswith("dashboard/"):
            run_dashboard = True
            run_platform = True
        elif path.startswith("harness/"):
            run_harness = True
            run_corpus = True
        elif path.startswith("tests/cases/") or path.startswith("tests/expected/"):
            run_corpus = True
            parts = path.split("/")
            if len(parts) >= 3 and parts[2]:
                corpus_families.add(parts[2])
        elif path.startswith("tests/"):
            run_corpus = True
        elif path.startswith("contracts/"):
            run_corpus = True

    affected_crates = reverse_closure(seed_crates, reverse_deps) if seed_crates else []
    affected_set = set(affected_crates)

    run_engine = bool(affected_crates)
    if "pgarbor-wasm" in affected_set:
        run_wasm = True
    if "pgarbor-ffi" in affected_set:
        run_ffi = True
    if "pgarbor-cli" in affected_set:
        run_corpus = True
        run_dashboard = True
        run_platform = True

    if not affected_crates:
        nextest_flags = ""
    elif affected_set == set(all_crates):
        nextest_flags = "--workspace"
    else:
        nextest_flags = " ".join(f"-p {name}" for name in affected_crates)

    return {
        "full_workspace": False,
        "changed_files": norm_files,
        "affected_crates": affected_crates,
        "nextest_flags": nextest_flags,
        "run_engine": run_engine,
        "run_wasm": run_wasm,
        "run_ffi": run_ffi,
        "run_dashboard": run_dashboard,
        "run_harness": run_harness,
        "run_corpus": run_corpus,
        "run_platform": run_platform,
        "affected_corpus_families": sorted(corpus_families),
    }


def git_changed_files(repo_root: Path, base: str, head: str) -> list[str]:
    proc = subprocess.run(
        ["git", "diff", "--no-renames", "--name-only", base, head],
        cwd=repo_root,
        check=True,
        capture_output=True,
        text=True,
    )
    return [line for line in proc.stdout.splitlines() if line.strip()]


def write_github_output(path: Path, result: dict[str, Any]) -> None:
    lines = [
        f"full_workspace={'true' if result['full_workspace'] else 'false'}",
        f"nextest_flags={result['nextest_flags']}",
        f"run_engine={'true' if result['run_engine'] else 'false'}",
        f"run_wasm={'true' if result['run_wasm'] else 'false'}",
        f"run_ffi={'true' if result['run_ffi'] else 'false'}",
        f"run_dashboard={'true' if result['run_dashboard'] else 'false'}",
        f"run_harness={'true' if result['run_harness'] else 'false'}",
        f"run_corpus={'true' if result['run_corpus'] else 'false'}",
        f"run_platform={'true' if result['run_platform'] else 'false'}",
        f"affected_corpus_families={','.join(result['affected_corpus_families'])}",
    ]
    with path.open("a", encoding="utf-8") as fh:
        for line in lines:
            fh.write(line + "\n")


def run_affected_tests(repo_root: Path, result: dict[str, Any]) -> int:
    affected = result["affected_crates"]
    if not affected:
        print("ci-affected: no Rust crates affected; nothing to run.")
        return 0

    flags = result["nextest_flags"].split()
    has_nextest = (
        shutil.which("cargo-nextest") is not None
        or subprocess.run(
            ["cargo", "nextest", "--version"],
            cwd=repo_root,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ).returncode
        == 0
    )
    if has_nextest:
        cmd = ["cargo", "nextest", "run", "--locked", *flags, "--no-fail-fast"]
    else:
        cmd = ["cargo", "test", "--locked", *flags, "--no-fail-fast"]
    print(f"ci-affected: running {' '.join(cmd)}", flush=True)
    return subprocess.run(cmd, cwd=repo_root).returncode


def _self_test() -> int:
    synthetic_metadata = {
        "workspace_root": "/repo",
        "workspace_members": [
            "common", "buildtool", "core", "fault", "engine", "cli", "ffi", "wasm", "standalone",
        ],
        "packages": [
            {"id": "common", "name": "pgarbor-common", "manifest_path": "/repo/crates/pgarbor-common/Cargo.toml", "dependencies": []},
            {"id": "buildtool", "name": "pgarbor-buildtool", "manifest_path": "/repo/crates/pgarbor-buildtool/Cargo.toml", "dependencies": []},
            {
                "id": "core",
                "name": "pgarbor-core",
                "manifest_path": "/repo/crates/pgarbor-core/Cargo.toml",
                "dependencies": [
                    {"name": "pgarbor-common", "kind": None, "source": None},
                    {"name": "pgarbor-buildtool", "kind": "build", "source": None},
                ],
            },
            {"id": "fault", "name": "pgarbor-fault", "manifest_path": "/repo/crates/pgarbor-fault/Cargo.toml", "dependencies": []},
            {
                "id": "engine",
                "name": "pgarbor",
                "manifest_path": "/repo/crates/pgarbor/Cargo.toml",
                "dependencies": [
                    {"name": "pgarbor-core", "kind": None, "source": None},
                    {"name": "pgarbor-fault", "kind": "dev", "source": None},
                    {"name": "serde", "kind": None, "source": "registry+https://github.com/rust-lang/crates.io-index"},
                ],
            },
            {
                "id": "cli",
                "name": "pgarbor-cli",
                "manifest_path": "/repo/crates/pgarbor-cli/Cargo.toml",
                "dependencies": [{"name": "pgarbor", "kind": None, "source": None}],
            },
            {
                "id": "ffi",
                "name": "pgarbor-ffi",
                "manifest_path": "/repo/crates/pgarbor-ffi/Cargo.toml",
                "dependencies": [{"name": "pgarbor", "kind": None, "source": None}],
            },
            {
                "id": "wasm",
                "name": "pgarbor-wasm",
                "manifest_path": "/repo/crates/pgarbor-wasm/Cargo.toml",
                "dependencies": [{"name": "pgarbor", "kind": None, "source": None}],
            },
            {
                "id": "standalone",
                "name": "pgarbor-standalone",
                "manifest_path": "/repo/crates/pgarbor-standalone/Cargo.toml",
                "dependencies": [],
            },
        ],
    }

    dir_to_name, reverse_deps = parse_workspace_metadata(synthetic_metadata)

    # 1. Transitive closure through normal dependencies (excludes unrelated crates).
    res = compute_affected(["crates/pgarbor-core/src/lib.rs"], dir_to_name, reverse_deps)
    assert not res["full_workspace"], res
    assert res["affected_crates"] == [
        "pgarbor", "pgarbor-cli", "pgarbor-core", "pgarbor-ffi", "pgarbor-wasm",
    ], res
    assert res["nextest_flags"] == "-p pgarbor -p pgarbor-cli -p pgarbor-core -p pgarbor-ffi -p pgarbor-wasm", res
    assert res["run_engine"] and res["run_wasm"] and res["run_ffi"] and res["run_corpus"] and res["run_platform"], res
    assert res["run_dashboard"], res
    assert not res["run_harness"], res

    # 2. Reverse closure through dev-dependencies.
    res = compute_affected(["crates/pgarbor-fault/src/lib.rs"], dir_to_name, reverse_deps)
    assert res["affected_crates"] == ["pgarbor", "pgarbor-cli", "pgarbor-fault", "pgarbor-ffi", "pgarbor-wasm"], res
    assert "pgarbor-standalone" not in res["affected_crates"], res

    # 3. Reverse closure through build-dependencies.
    res = compute_affected(["crates/pgarbor-buildtool/src/lib.rs"], dir_to_name, reverse_deps)
    assert res["affected_crates"] == [
        "pgarbor", "pgarbor-buildtool", "pgarbor-cli", "pgarbor-core", "pgarbor-ffi", "pgarbor-wasm",
    ], res

    # 4. Root / global config changes trigger full workspace.
    for trigger in (
        "Cargo.toml",
        "Cargo.lock",
        "clippy.toml",
        "rust-toolchain.toml",
        "mise.toml",
        ".cargo/config.toml",
        "contracts/reference/pg18/pg_keywords.csv",
        ".github/workflows/ci.yml",
        ".mise/tasks/test",
        "include/pgarbor.h",
        "scripts/check_code_health.py",
        "scripts/code_health_baseline.json",
    ):
        res = compute_affected([trigger], dir_to_name, reverse_deps)
        assert res["full_workspace"], f"{trigger} did not trigger full_workspace"
        assert res["nextest_flags"] == "--workspace", trigger
        assert all(
            res[k] for k in ("run_engine", "run_wasm", "run_ffi", "run_dashboard", "run_harness", "run_corpus", "run_platform")
        ), trigger

    # 5. Doc-only changes trigger nothing.
    res = compute_affected(["README.md", "docs/PARITY.md", "contracts/amendments/001.md", "AGENTS.md"], dir_to_name, reverse_deps)
    assert not res["full_workspace"], res
    assert res["affected_crates"] == [], res
    assert res["nextest_flags"] == "", res
    assert not any(
        res[k] for k in ("run_engine", "run_wasm", "run_ffi", "run_dashboard", "run_harness", "run_corpus", "run_platform")
    ), res

    # 6. WASM-only changes (crate and demo).
    res = compute_affected(["crates/pgarbor-wasm/src/lib.rs"], dir_to_name, reverse_deps)
    assert res["affected_crates"] == ["pgarbor-wasm"], res
    assert res["nextest_flags"] == "-p pgarbor-wasm", res
    assert res["run_engine"] and res["run_wasm"], res
    assert not any(res[k] for k in ("run_ffi", "run_dashboard", "run_harness", "run_corpus", "run_platform")), res

    res = compute_affected(["demo/build.sh"], dir_to_name, reverse_deps)
    assert res["affected_crates"] == [], res
    assert res["run_wasm"] and res["run_platform"], res
    assert not any(res[k] for k in ("run_engine", "run_ffi", "run_dashboard", "run_harness", "run_corpus")), res

    # 7. Harness-only changes.
    res = compute_affected(["harness/pgarbor_harness/runner/embedded.py"], dir_to_name, reverse_deps)
    assert res["affected_crates"] == [], res
    assert res["run_harness"] and res["run_corpus"], res
    assert not any(res[k] for k in ("run_engine", "run_wasm", "run_ffi", "run_dashboard", "run_platform")), res

    # 8. Corpus family detection.
    res = compute_affected(
        ["tests/cases/arrays/basic.json", "tests/expected/jsonb/ops.json", "tests/cases/arrays/edge.json"],
        dir_to_name,
        reverse_deps,
    )
    assert res["run_corpus"], res
    assert res["affected_corpus_families"] == ["arrays", "jsonb"], res
    assert not any(res[k] for k in ("run_engine", "run_wasm", "run_ffi", "run_dashboard", "run_harness", "run_platform")), res

    # 9. FFI-only, dashboard-only, platform-only, newly covered blind spots, and --all.
    res = compute_affected(["bindings/python/tests/test_smoke.py"], dir_to_name, reverse_deps)
    assert res["run_ffi"] and not res["run_engine"] and not res["run_corpus"] and not res["run_wasm"], res

    res = compute_affected(["bindings/node/foo.js"], dir_to_name, reverse_deps)
    assert res["run_ffi"] and not res["run_engine"] and not res["run_corpus"] and not res["run_wasm"], res

    for plat_path in (
        "editors/vscode/package.json",
        "tools/pgarbor-pg-host/pgarbor_pg_host.c",
        "packaging/install.sh",
        "scripts/oracle-smoke.py",
    ):
        res = compute_affected([plat_path], dir_to_name, reverse_deps)
        assert res["run_platform"] and not res["run_engine"] and not res["run_dashboard"], (plat_path, res)

    res = compute_affected(["dashboard/app.jsx"], dir_to_name, reverse_deps)
    assert res["run_dashboard"] and res["run_platform"] and not res["run_engine"] and not res["run_corpus"], res

    res = compute_affected(["cloud/web.py"], dir_to_name, reverse_deps)
    assert res["run_platform"] and not res["run_engine"] and not res["run_dashboard"], res

    res = compute_affected([], dir_to_name, reverse_deps, force_all=True)
    assert res["full_workspace"] and res["nextest_flags"] == "--workspace", res

    print("ci-affected self-test: 9/9 checks passed.")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", default="HEAD^1", help="Git base revision to diff against (default: HEAD^1)")
    parser.add_argument("--head", default="HEAD", help="Git head revision to diff against (default: HEAD)")
    parser.add_argument("--all", action="store_true", help="Force full workspace affected")
    parser.add_argument("--github-output", type=Path, help="Append key=value outputs to this GitHub Actions output file")
    parser.add_argument("--repo-root", type=Path, help="Repository root (defaults to parent of scripts/)")
    parser.add_argument("--self-test", action="store_true", help="Run synthetic DAG unit tests and exit")
    parser.add_argument("--run", action="store_true", help="Run affected Rust crate tests via cargo nextest (or cargo test)")
    args = parser.parse_args(argv)

    if args.self_test:
        return _self_test()

    repo_root = (args.repo_root or Path(__file__).resolve().parent.parent).resolve()
    dir_to_name, reverse_deps = load_workspace_graph(repo_root)
    changed_files: list[str] = []
    if not args.all:
        changed_files = git_changed_files(repo_root, args.base, args.head)

    result = compute_affected(changed_files, dir_to_name, reverse_deps, force_all=args.all)
    if args.github_output is not None:
        write_github_output(args.github_output, result)

    print(json.dumps(result, indent=2))
    if args.run:
        return run_affected_tests(repo_root, result)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
