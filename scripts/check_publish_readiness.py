#!/usr/bin/env python3
"""Validate PGArbor publishing readiness across crates, bindings, images, and workflows.

Modes:
  (default)            Run live workspace readiness checks and print a report.
  --print-crate-order  Print deterministic topological `cargo publish` order (one per line).
  --strict-crates      Promote crates.io readiness warnings to errors.
  --self-test          Run hermetic self-tests against temporary fixtures.
"""

from __future__ import annotations

import argparse
import heapq
import json
import re
import sys
import tempfile
import tomllib
from dataclasses import dataclass, field
from pathlib import Path

try:
    import yaml  # type: ignore
except ImportError:  # pragma: no cover - fallback when PyYAML is unavailable
    yaml = None

SEMVER_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$")
SHA_PIN_RE = re.compile(r"^[0-9a-f]{40}$")
EXPECTED_WORKFLOW_JOBS = (
    "validate",
    "ghcr-dropin",
    "github-npm",
    "verify-github-npm",
    "pypi",
    "npmjs",
    "cargo-archives",
    "crates",
    "homebrew",
)
HOMEBREW_PLACEHOLDERS = (
    "{{VERSION}}",
    "{{TAG}}",
    "{{REPO}}",
    "{{DARWIN_ARM64_SHA256}}",
    "{{LINUX_X64_SHA256}}",
)


@dataclass
class CrateInfo:
    name: str
    path: Path
    publish: bool
    version: str | None
    description: str | None
    license_value: str | None
    repository: str | None
    internal_deps: list[tuple[str, bool, bool]] = field(default_factory=list)
    # Each entry: (dep_crate_name, is_optional, has_explicit_version)


@dataclass
class Report:
    errors: list[str] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)
    infos: list[str] = field(default_factory=list)

    def error(self, msg: str) -> None:
        self.errors.append(msg)

    def warn(self, msg: str) -> None:
        self.warnings.append(msg)

    def info(self, msg: str) -> None:
        self.infos.append(msg)


def _resolve_ws_field(pkg: dict, ws_pkg: dict, key: str) -> str | None:
    raw = pkg.get(key)
    if raw is None:
        return None
    if isinstance(raw, dict) and raw.get("workspace") is True:
        resolved = ws_pkg.get(key)
        return str(resolved) if resolved is not None else None
    return str(raw)


def _dep_sections(manifest: dict) -> list[dict]:
    sections: list[dict] = []
    for key in ("dependencies", "build-dependencies"):
        sec = manifest.get(key)
        if isinstance(sec, dict):
            sections.append(sec)
    target = manifest.get("target")
    if isinstance(target, dict):
        for target_cfg in target.values():
            if not isinstance(target_cfg, dict):
                continue
            for key in ("dependencies", "build-dependencies"):
                sec = target_cfg.get(key)
                if isinstance(sec, dict):
                    sections.append(sec)
    return sections


def _has_explicit_version(spec: object, dep_key: str, ws_deps: dict) -> bool:
    if isinstance(spec, str):
        return bool(spec.strip())
    if not isinstance(spec, dict):
        return False
    if spec.get("version"):
        return True
    if spec.get("workspace") is True:
        ws_spec = ws_deps.get(dep_key)
        if isinstance(ws_spec, str):
            return bool(ws_spec.strip())
        if isinstance(ws_spec, dict):
            return bool(ws_spec.get("version"))
    return False


def load_workspace(root: Path) -> tuple[dict[str, CrateInfo], dict]:
    cargo_path = root / "Cargo.toml"
    if not cargo_path.is_file():
        raise FileNotFoundError(f"Missing workspace manifest: {cargo_path}")
    ws_data = tomllib.loads(cargo_path.read_text(encoding="utf-8"))
    ws = ws_data.get("workspace")
    if not isinstance(ws, dict):
        raise ValueError("Root Cargo.toml is missing [workspace]")
    ws_pkg = ws.get("package") or {}
    ws_deps = ws.get("dependencies") or {}
    member_paths = ws.get("members") or []

    raw_manifests: dict[str, tuple[Path, dict]] = {}
    for member in member_paths:
        member_dir = root / member
        manifest_path = member_dir / "Cargo.toml"
        if not manifest_path.is_file():
            raise FileNotFoundError(f"Missing member Cargo.toml: {manifest_path}")
        manifest = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
        pkg = manifest.get("package") or {}
        name = pkg.get("name")
        if not isinstance(name, str) or not name:
            raise ValueError(f"Member {manifest_path} is missing [package].name")
        raw_manifests[name] = (member_dir, manifest)

    crates: dict[str, CrateInfo] = {}
    for name, (member_dir, manifest) in raw_manifests.items():
        pkg = manifest["package"]
        publish_raw = pkg.get("publish", True)
        publish = publish_raw is not False and publish_raw != []
        version = _resolve_ws_field(pkg, ws_pkg, "version")
        description = pkg.get("description")
        if description is not None:
            description = str(description).strip() or None
        license_value = _resolve_ws_field(pkg, ws_pkg, "license") or _resolve_ws_field(
            pkg, ws_pkg, "license-file"
        )
        repository = _resolve_ws_field(pkg, ws_pkg, "repository")

        seen_deps: dict[str, tuple[bool, bool]] = {}
        for sec in _dep_sections(manifest):
            for dep_key, spec in sec.items():
                if isinstance(spec, dict):
                    target_name = spec.get("package", dep_key)
                    optional = bool(spec.get("optional", False))
                else:
                    target_name = dep_key
                    optional = False
                if target_name not in raw_manifests:
                    continue
                has_ver = _has_explicit_version(spec, dep_key, ws_deps)
                prev = seen_deps.get(target_name)
                if prev is None:
                    seen_deps[target_name] = (optional, has_ver)
                else:
                    seen_deps[target_name] = (prev[0] and optional, prev[1] and has_ver)

        internal_deps = sorted((dep, opt, ver) for dep, (opt, ver) in seen_deps.items())
        crates[name] = CrateInfo(
            name=name,
            path=member_dir,
            publish=publish,
            version=version,
            description=description,
            license_value=license_value,
            repository=repository,
            internal_deps=internal_deps,
        )

    return crates, ws_data


def topological_publish_order(crates: dict[str, CrateInfo], *, include_unpublished: bool = False) -> list[str]:
    selected = {
        name: info
        for name, info in crates.items()
        if include_unpublished or info.publish
    }
    in_degree: dict[str, int] = {name: 0 for name in selected}
    dependents: dict[str, list[str]] = {name: [] for name in selected}

    for name, info in selected.items():
        for dep_name, _optional, _has_ver in info.internal_deps:
            if dep_name in selected:
                in_degree[name] += 1
                dependents[dep_name].append(name)

    heap: list[str] = [name for name, deg in in_degree.items() if deg == 0]
    heapq.heapify(heap)
    order: list[str] = []

    while heap:
        current = heapq.heappop(heap)
        order.append(current)
        for nxt in dependents[current]:
            in_degree[nxt] -= 1
            if in_degree[nxt] == 0:
                heapq.heappush(heap, nxt)

    if len(order) != len(selected):
        cycle_nodes = sorted(name for name, deg in in_degree.items() if deg > 0)
        raise ValueError(f"Dependency cycle detected among crates: {', '.join(cycle_nodes)}")

    return order


def check_crates(root: Path, report: Report, *, strict_crates: bool = False) -> list[str]:
    crates, _ws = load_workspace(root)
    excluded = sorted(name for name, info in crates.items() if not info.publish)
    if excluded:
        report.info(f"Excluded crates (publish = false): {', '.join(excluded)}")

    unversioned_crates: list[str] = []
    for name in sorted(crates):
        info = crates[name]
        if not info.publish:
            continue
        for field_name, val in (
            ("version", info.version),
            ("description", info.description),
            ("license", info.license_value),
            ("repository", info.repository),
        ):
            if not val:
                report.error(f"crate {name}: missing required metadata '{field_name}'")

        crate_unversioned: list[str] = []
        for dep_name, is_optional, has_ver in info.internal_deps:
            dep_info = crates[dep_name]
            if not dep_info.publish:
                msg = (
                    f"crate {name}: {'optional ' if is_optional else ''}dependency on "
                    f"non-publishable crate '{dep_name}' (publish = false)"
                )
                if is_optional:
                    if strict_crates:
                        report.error(msg)
                    else:
                        report.warn(msg)
                else:
                    report.error(msg)
            if not has_ver:
                crate_unversioned.append(dep_name)
        if crate_unversioned:
            unversioned_crates.append(f"{name} ({', '.join(crate_unversioned)})")

    if unversioned_crates:
        msg = (
            "crates.io requires explicit version on workspace path dependencies before live publish: "
            + "; ".join(unversioned_crates)
        )
        if strict_crates:
            report.error(msg)
        else:
            report.warn(msg)

    # Validate acyclicity across the full workspace graph too.
    topological_publish_order(crates, include_unpublished=True)
    order = topological_publish_order(crates, include_unpublished=False)
    report.info(f"Publishable crate order ({len(order)} crates): {' -> '.join(order)}")
    return order


def check_version_file(root: Path, report: Report) -> str | None:
    path = root / "packaging/VERSION"
    if not path.is_file():
        report.error("missing packaging/VERSION")
        return None
    version = path.read_text(encoding="utf-8").strip()
    if not SEMVER_RE.fullmatch(version):
        report.error(f"packaging/VERSION is not valid semver: {version!r}")
        return None
    report.info(f"packaging/VERSION: {version}")
    return version


def check_node_manifest(root: Path, report: Report) -> None:
    path = root / "bindings/node/package.json"
    if not path.is_file():
        report.error("missing bindings/node/package.json")
        return
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        report.error(f"bindings/node/package.json invalid JSON: {exc}")
        return
    for key in ("name", "version", "license", "repository", "main"):
        if not data.get(key):
            report.error(f"bindings/node/package.json missing required field '{key}'")
    if data.get("private") is True:
        report.warn(
            "bindings/node/package.json has '\"private\": true' "
            "(stripped by packaging/npm-ghpkg.py and publish.yml during staging)"
        )
    else:
        report.info("bindings/node/package.json is not marked private")


def check_python_manifest(root: Path, report: Report) -> None:
    path = root / "bindings/python/pyproject.toml"
    if not path.is_file():
        report.error("missing bindings/python/pyproject.toml")
        return
    try:
        data = tomllib.loads(path.read_text(encoding="utf-8"))
    except tomllib.TOMLDecodeError as exc:
        report.error(f"bindings/python/pyproject.toml invalid TOML: {exc}")
        return
    project = data.get("project")
    if not isinstance(project, dict):
        report.error("bindings/python/pyproject.toml missing [project]")
        return
    for key in ("name", "version", "license", "requires-python"):
        if not project.get(key):
            report.error(f"bindings/python/pyproject.toml missing [project].{key}")
    classifiers = project.get("classifiers") or []
    if "Private :: Do Not Upload" in classifiers:
        report.warn(
            "bindings/python/pyproject.toml includes 'Private :: Do Not Upload' classifier "
            "(remove before live PyPI upload)"
        )
    else:
        report.info("bindings/python/pyproject.toml has no 'Private :: Do Not Upload' classifier")


def check_dockerfiles(root: Path, report: Report) -> None:
    for rel in ("Dockerfile", "Dockerfile.postgres-dropin"):
        path = root / rel
        if not path.is_file():
            report.error(f"missing {rel}")
            continue
        text = path.read_text(encoding="utf-8")
        if "FROM " not in text:
            report.error(f"{rel} does not contain a FROM instruction")
        else:
            report.info(f"{rel}: present")


def check_packaging_templates(root: Path, report: Report) -> None:
    tmpl = root / "packaging/homebrew/pgarbor.rb.tmpl"
    if not tmpl.is_file():
        report.error("missing packaging/homebrew/pgarbor.rb.tmpl")
    else:
        text = tmpl.read_text(encoding="utf-8")
        missing = [ph for ph in HOMEBREW_PLACEHOLDERS if ph not in text]
        if missing:
            report.error(f"packaging/homebrew/pgarbor.rb.tmpl missing placeholders: {', '.join(missing)}")
        else:
            report.info("packaging/homebrew/pgarbor.rb.tmpl: placeholders OK")

    ghpkg = root / "packaging/npm-ghpkg.py"
    if not ghpkg.is_file():
        report.error("missing packaging/npm-ghpkg.py")
    else:
        report.info("packaging/npm-ghpkg.py: present")


def check_workflow(root: Path, report: Report) -> None:
    path = root / ".github/workflows/publish.yml"
    if not path.is_file():
        report.error("missing .github/workflows/publish.yml")
        return

    text = path.read_text(encoding="utf-8")
    uses_refs = re.findall(r"^\s*-?\s*uses:\s*([^\s#]+)", text, flags=re.MULTILINE)
    if not uses_refs:
        report.error(".github/workflows/publish.yml contains no action uses: references")
    for ref in uses_refs:
        if "@" not in ref:
            report.error(f".github/workflows/publish.yml unpinned action: {ref}")
            continue
        sha = ref.rsplit("@", 1)[1]
        if not SHA_PIN_RE.fullmatch(sha):
            report.error(f".github/workflows/publish.yml action not pinned to 40-char SHA: {ref}")

    if yaml is not None:
        try:
            doc = yaml.safe_load(text)
        except Exception as exc:  # pragma: no cover - PyYAML error class
            report.error(f".github/workflows/publish.yml invalid YAML: {exc}")
            return
        if not isinstance(doc, dict):
            report.error(".github/workflows/publish.yml root must be a YAML mapping")
            return
        if doc.get("permissions") != {}:
            report.error(".github/workflows/publish.yml must set top-level 'permissions: {}'")
        # PyYAML 1.1 parses bare `on:` as boolean True.
        if "on" not in doc and True not in doc:
            report.error(".github/workflows/publish.yml missing 'on:' trigger block")
        jobs = doc.get("jobs")
        if not isinstance(jobs, dict):
            report.error(".github/workflows/publish.yml missing 'jobs:' mapping")
            return
        missing_jobs = [job for job in EXPECTED_WORKFLOW_JOBS if job not in jobs]
        if missing_jobs:
            report.error(f".github/workflows/publish.yml missing jobs: {', '.join(missing_jobs)}")
        else:
            report.info(f".github/workflows/publish.yml: valid YAML with all {len(EXPECTED_WORKFLOW_JOBS)} jobs and SHA-pinned actions")
    else:
        if not re.search(r"^permissions:\s*\{\s*\}\s*$", text, flags=re.MULTILINE):
            report.error(".github/workflows/publish.yml must set top-level 'permissions: {}'")
        missing_jobs = [
            job for job in EXPECTED_WORKFLOW_JOBS
            if not re.search(rf"^  {re.escape(job)}:\s*$", text, flags=re.MULTILINE)
        ]
        if missing_jobs:
            report.error(f".github/workflows/publish.yml missing jobs: {', '.join(missing_jobs)}")
        else:
            report.info(".github/workflows/publish.yml: structural check OK (PyYAML not installed)")


def run_all_checks(root: Path, *, strict_crates: bool = False) -> Report:
    report = Report()
    try:
        check_crates(root, report, strict_crates=strict_crates)
    except Exception as exc:
        report.error(f"workspace check failed: {exc}")
    check_version_file(root, report)
    check_node_manifest(root, report)
    check_python_manifest(root, report)
    check_dockerfiles(root, report)
    check_packaging_templates(root, report)
    check_workflow(root, report)
    return report


def _write_fixture_workspace(root: Path) -> None:
    (root / "crates/a").mkdir(parents=True)
    (root / "crates/b").mkdir(parents=True)
    (root / "crates/c").mkdir(parents=True)
    (root / "crates/priv").mkdir(parents=True)
    (root / "packaging/homebrew").mkdir(parents=True)
    (root / "bindings/node").mkdir(parents=True)
    (root / "bindings/python").mkdir(parents=True)
    (root / ".github/workflows").mkdir(parents=True)

    (root / "Cargo.toml").write_text(
        """
[workspace]
members = ["crates/a", "crates/b", "crates/c", "crates/priv"]

[workspace.package]
version = "0.1.0"
license = "MIT"
repository = "https://example.invalid/repo"

[workspace.dependencies]
a = { path = "crates/a" }
b = { path = "crates/b" }
priv = { path = "crates/priv" }
""",
        encoding="utf-8",
    )
    (root / "crates/a/Cargo.toml").write_text(
        """
[package]
name = "a"
description = "base"
version.workspace = true
license.workspace = true
repository.workspace = true
""",
        encoding="utf-8",
    )
    (root / "crates/b/Cargo.toml").write_text(
        """
[package]
name = "b"
description = "mid"
version.workspace = true
license.workspace = true
repository.workspace = true

[target.'cfg(not(target_arch = "wasm32"))'.dependencies]
a_alias = { package = "a", workspace = true }
""",
        encoding="utf-8",
    )
    (root / "crates/c/Cargo.toml").write_text(
        """
[package]
name = "c"
description = "top"
version.workspace = true
license.workspace = true
repository.workspace = true

[dependencies]
a = { workspace = true }
b = { workspace = true }
priv = { workspace = true, optional = true }
""",
        encoding="utf-8",
    )
    (root / "crates/priv/Cargo.toml").write_text(
        """
[package]
name = "priv"
description = "internal only"
version.workspace = true
license.workspace = true
repository.workspace = true
publish = false

[dependencies]
a = { workspace = true }
""",
        encoding="utf-8",
    )
    (root / "packaging/VERSION").write_text("0.1.0-pre-alpha.1\n", encoding="utf-8")
    (root / "bindings/node/package.json").write_text(
        json.dumps(
            {
                "name": "demo",
                "version": "0.1.0",
                "private": True,
                "license": "MIT",
                "repository": "https://example.invalid/repo",
                "main": "index.js",
            }
        ),
        encoding="utf-8",
    )
    (root / "bindings/python/pyproject.toml").write_text(
        """
[project]
name = "demo"
version = "0.1.0"
license = "MIT"
requires-python = ">=3.9"
classifiers = ["Private :: Do Not Upload"]
""",
        encoding="utf-8",
    )
    (root / "Dockerfile").write_text("FROM scratch\n", encoding="utf-8")
    (root / "Dockerfile.postgres-dropin").write_text("FROM scratch\n", encoding="utf-8")
    (root / "packaging/homebrew/pgarbor.rb.tmpl").write_text(
        " ".join(HOMEBREW_PLACEHOLDERS) + "\n",
        encoding="utf-8",
    )
    (root / "packaging/npm-ghpkg.py").write_text("#!/usr/bin/env python3\n", encoding="utf-8")
    jobs_yaml = "\n".join(
        f"  {job}:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1\n"
        for job in EXPECTED_WORKFLOW_JOBS
    )
    (root / ".github/workflows/publish.yml").write_text(
        f"name: Publish\non:\n  workflow_dispatch:\npermissions: {{}}\njobs:\n{jobs_yaml}",
        encoding="utf-8",
    )


def self_test() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        _write_fixture_workspace(root)

        report = run_all_checks(root)
        assert not report.errors, f"Unexpected errors: {report.errors}"
        assert any("publish = false" in msg for msg in report.infos)
        assert any("optional dependency" in msg for msg in report.warnings)

        crates, _ = load_workspace(root)
        order = topological_publish_order(crates)
        assert order == ["a", "b", "c"], f"Unexpected order: {order}"

        strict_report = run_all_checks(root, strict_crates=True)
        assert strict_report.errors, "Expected --strict-crates to fail on unversioned/optional-nonpub deps"

        # Verify missing required metadata fails.
        (root / "crates/a/Cargo.toml").write_text(
            "[package]\nname = \"a\"\nversion.workspace = true\nlicense.workspace = true\nrepository.workspace = true\n",
            encoding="utf-8",
        )
        missing_meta = run_all_checks(root)
        assert any("description" in err for err in missing_meta.errors)
        (root / "crates/a/Cargo.toml").write_text(
            "[package]\nname = \"a\"\ndescription = \"base\"\nversion.workspace = true\nlicense.workspace = true\nrepository.workspace = true\n",
            encoding="utf-8",
        )

        # Verify required dep on publish=false crate fails.
        (root / "crates/c/Cargo.toml").write_text(
            "[package]\nname = \"c\"\ndescription = \"top\"\nversion.workspace = true\nlicense.workspace = true\nrepository.workspace = true\n[dependencies]\npriv = { workspace = true }\n",
            encoding="utf-8",
        )
        bad_dep = run_all_checks(root)
        assert any("non-publishable crate 'priv'" in err for err in bad_dep.errors)

        # Verify cycle detection.
        (root / "crates/a/Cargo.toml").write_text(
            "[package]\nname = \"a\"\ndescription = \"base\"\nversion.workspace = true\nlicense.workspace = true\nrepository.workspace = true\n[dependencies]\nb = { workspace = true }\n",
            encoding="utf-8",
        )
        crates_cycle, _ = load_workspace(root)
        try:
            topological_publish_order(crates_cycle)
        except ValueError as exc:
            assert "cycle" in str(exc).lower()
        else:
            raise AssertionError("Expected cycle detection ValueError")

        # Verify unpinned GitHub Action fails.
        wf = root / ".github/workflows/publish.yml"
        wf.write_text(
            wf.read_text(encoding="utf-8").replace(
                "3d3c42e5aac5ba805825da76410c181273ba90b1",
                "v4",
            ),
            encoding="utf-8",
        )
        wf_report = Report()
        check_workflow(root, wf_report)
        assert any("40-char SHA" in err for err in wf_report.errors)

    print("scripts/check_publish_readiness.py self-test PASSED")


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Check PGArbor publishing readiness.")
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[1], help="Repository root.")
    parser.add_argument("--self-test", action="store_true", help="Run hermetic self-tests and exit.")
    parser.add_argument("--print-crate-order", action="store_true", help="Print topological cargo publish order.")
    parser.add_argument("--strict-crates", action="store_true", help="Fail on crates.io warnings.")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    if args.self_test:
        self_test()
        return 0

    root = args.root.resolve()
    if args.print_crate_order:
        try:
            crates, _ = load_workspace(root)
            order = topological_publish_order(crates, include_unpublished=False)
        except Exception as exc:
            print(f"error: {exc}", file=sys.stderr)
            return 1
        for name in order:
            print(name)
        return 0

    report = run_all_checks(root, strict_crates=args.strict_crates)
    for msg in report.infos:
        print(f"INFO: {msg}")
    for msg in report.warnings:
        print(f"WARN: {msg}")
    for msg in report.errors:
        print(f"ERROR: {msg}")

    if report.errors:
        print(
            f"FAIL: {len(report.errors)} error(s), {len(report.warnings)} warning(s)",
            file=sys.stderr,
        )
        return 1

    print(f"PASS: 0 errors, {len(report.warnings)} warning(s)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
