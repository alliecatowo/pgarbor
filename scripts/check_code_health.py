#!/usr/bin/env python3
"""Deterministic code-health & lint ratchet gate for PGArbor.

Stdlib-only Python 3 (zero external deps, no `cargo fmt` check).
Enforces hard invariants immediately and ratchets legacy metrics monotonically
downward against `scripts/code_health_baseline.json`.
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys
from typing import Any

DEFAULT_BASELINE_PATH = Path("scripts/code_health_baseline.json")
NEW_FILE_LOC_LIMIT = 800

# Patterns for hard invariants.
INCLUDE_MACRO_RE = re.compile(r'include_(?:str|bytes)!\s*\(([^;]{0,400})\)', re.DOTALL)
CLAUDE_SESSION_LINK_RE = re.compile(
    r'https?://(?:www\.)?claude\.ai/(?:chat|code|share)/[^\s)>\]]+|claude\.ai/(?:chat|share)/|claude\.ai/code/session',
    re.IGNORECASE,
)
HEADER_FN_RE = re.compile(
    r'\b(?:const\s+)?(?:char|int|void|uint32_t|uint64_t)\s*\*?\s*(pga(?:rbor)?_[A-Za-z0-9_]+)\s*\(',
)
RUST_FFI_FN_RE = re.compile(
    r'#\[(?:unsafe\()?no_mangle\)?\]\s*(?:#\[[^\]]*\]\s*)*pub\s+(?:unsafe\s+)?extern\s+"C"\s+fn\s+(pga(?:rbor)?_[A-Za-z0-9_]+)\s*\(',
    re.DOTALL,
)
ALLOW_ATTR_RE = re.compile(r'#!?\[allow\(')
UNSAFE_SITE_RE = re.compile(r'\bunsafe\s*(?:\{|fn\b|extern\b|impl\b|trait\b)')
UNIMPL_SITE_RE = re.compile(r'PgError::unimplemented\b')
# Unchecked integer .abs() heuristic: `.abs()` on non-float-looking expressions in Rust code
# (we filter out obvious float literals / `.0` / `f32`/`f64` casts to focus on integer/unchecked hits,
# and also record the raw non-test count).
ABS_CALL_RE = re.compile(r'\.abs\(\)')
SEMVER_RE = re.compile(r'^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$')


def _git_ls_files(repo_root: Path, *paths: str) -> list[str]:
    cmd = ["git", "ls-files", "-z"]
    if paths:
        cmd.append("--")
        cmd.extend(paths)
    proc = subprocess.run(cmd, cwd=repo_root, check=True, capture_output=True)
    raw = proc.stdout.decode("utf-8", errors="replace")
    return [p for p in raw.split("\0") if p]


def _read_text(path: Path) -> str:
    try:
        return path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return ""


def _strip_rust_line_comment(line: str) -> str:
    # Simple comment stripper for heuristic line checks (does not parse raw strings).
    idx = line.find("//")
    if idx != -1:
        return line[:idx]
    return line


def _check_escaping_includes(repo_root: Path, rust_files: list[str]) -> list[str]:
    violations: list[str] = []
    for rel in rust_files:
        text = _read_text(repo_root / rel)
        for m in INCLUDE_MACRO_RE.finditer(text):
            arg = m.group(1)
            if "../../../" in arg:
                line_no = text.count("\n", 0, m.start()) + 1
                violations.append(f"{rel}:{line_no}: workspace-escaping include macro: {m.group(0).strip()}")
    return violations


def _check_claude_session_links(repo_root: Path, all_files: list[str]) -> list[str]:
    violations: list[str] = []
    for rel in all_files:
        if rel.startswith("docs/audits/"):
            continue
        # Only inspect text-like source/docs files.
        suffix = Path(rel).suffix.lower()
        if suffix not in {
            ".rs", ".py", ".js", ".mjs", ".cjs", ".ts", ".tsx", ".jsx",
            ".go", ".c", ".h", ".sh", ".ps1", ".md", ".toml", ".yml", ".yaml",
            ".json", ".txt", ".sql",
        } and Path(rel).name not in {"Makefile", "Dockerfile", "AGENTS.md", "README"}:
            continue
        text = _read_text(repo_root / rel)
        for idx, line in enumerate(text.splitlines(), 1):
            if CLAUDE_SESSION_LINK_RE.search(line):
                violations.append(f"{rel}:{idx}: claude.ai session link forbidden")
    return violations


def _check_ffi_header_sync(repo_root: Path) -> dict[str, Any]:
    header_path = repo_root / "include/pgarbor.h"
    ffi_dir = repo_root / "crates/pgarbor-ffi/src"
    if not header_path.is_file() or not ffi_dir.is_dir():
        return {"ok": True, "header_count": 0, "rust_count": 0, "missing_in_rust": [], "missing_in_header": []}

    header_text = _read_text(header_path)
    # Strip C comments so prose examples do not trigger matches.
    header_clean = re.sub(r'/\*.*?\*/', '', header_text, flags=re.S)
    header_fns = set(HEADER_FN_RE.findall(header_clean))

    rust_fns: set[str] = set()
    for rs_path in sorted(ffi_dir.rglob("*.rs")):
        rust_fns.update(RUST_FFI_FN_RE.findall(_read_text(rs_path)))

    missing_in_rust = sorted(header_fns - rust_fns)
    missing_in_header = sorted(rust_fns - header_fns)
    return {
        "ok": not missing_in_rust and not missing_in_header,
        "header_count": len(header_fns),
        "rust_count": len(rust_fns),
        "missing_in_rust": missing_in_rust,
        "missing_in_header": missing_in_header,
    }


def _check_contrib_controls_overlap(repo_root: Path) -> dict[str, Any]:
    ext_misc = repo_root / "crates/pgarbor-catalog/src/ddl/ext_misc.rs"
    contrib = repo_root / "crates/pgarbor-catalog/src/ddl/contrib.rs"
    if not ext_misc.is_file() or not contrib.is_file():
        return {"present": False, "contrib_count": 0, "controls_count": 0, "overlap": []}

    m1 = re.search(r'const\s+CONTRIB_EXTENSIONS\s*:\s*&\[&str\]\s*=\s*&\[(.*?)\];', _read_text(ext_misc), re.S)
    m2 = re.search(r'static\s+CONTROLS\s*:\s*&\[Control\]\s*=\s*&\[(.*?)\n\];', _read_text(contrib), re.S)
    if not m1 or not m2:
        return {"present": False, "contrib_count": 0, "controls_count": 0, "overlap": []}

    contrib_set = set(re.findall(r'"([^"]+)"', m1.group(1)))
    controls_set = set(re.findall(r'name:\s*"([^"]+)"', m2.group(1)))
    overlap = sorted(contrib_set & controls_set)
    return {
        "present": True,
        "contrib_count": len(contrib_set),
        "controls_count": len(controls_set),
        "overlap": overlap,
    }


def _check_packaging_versions(repo_root: Path) -> dict[str, Any]:
    version_file = repo_root / "packaging/VERSION"
    if not version_file.is_file():
        return {"valid": False, "canonical": None, "error": "packaging/VERSION missing", "manifests": {}, "drift": ["packaging/VERSION missing"]}

    canonical = version_file.read_text(encoding="utf-8").strip()
    valid = bool(SEMVER_RE.match(canonical))
    manifests: dict[str, str | None] = {}

    # Cargo.toml [workspace.package].version
    cargo_toml = repo_root / "Cargo.toml"
    if cargo_toml.is_file():
        m = re.search(r'(?m)^\[workspace\.package\](?:.*?\n)version\s*=\s*"([^"]+)"', _read_text(cargo_toml), re.S)
        manifests["Cargo.toml"] = m.group(1) if m else None

    # bindings/python/pyproject.toml
    pyproj = repo_root / "bindings/python/pyproject.toml"
    if pyproj.is_file():
        m = re.search(r'(?m)^version\s*=\s*"([^"]+)"', _read_text(pyproj))
        manifests["bindings/python/pyproject.toml"] = m.group(1) if m else None

    # JSON manifests
    for rel in (
        "bindings/node/package.json",
        "editors/vscode/package.json",
        "plugins/pgarbor/plugin.json",
        "plugins/pgarbor/.claude-plugin/plugin.json",
    ):
        p = repo_root / rel
        if p.is_file():
            try:
                manifests[rel] = str(json.loads(_read_text(p)).get("version"))
            except json.JSONDecodeError:
                manifests[rel] = None

    # packaging/install.sh DEFAULT_VERSION
    install_sh = repo_root / "packaging/install.sh"
    if install_sh.is_file():
        m = re.search(r'(?m)^DEFAULT_VERSION="v?([^"]+)"', _read_text(install_sh))
        manifests["packaging/install.sh"] = m.group(1) if m else None

    pep440 = canonical
    m_pre = re.fullmatch(r"([0-9]+[.][0-9]+[.][0-9]+)-pre-alpha[.]([1-9][0-9]*)", canonical)
    if m_pre:
        pep440 = f"{m_pre.group(1)}a{m_pre.group(2)}"

    drift = sorted(
        k
        for k, v in manifests.items()
        if v != (pep440 if k == "bindings/python/pyproject.toml" else canonical)
    )
    return {
        "valid": valid,
        "canonical": canonical,
        "error": None if valid else f"invalid semver-like version: {canonical!r}",
        "manifests": manifests,
        "drift": drift,
    }


def _collect_unchecked_abs(repo_root: Path, rust_files: list[str]) -> list[str]:
    """Collect non-test `.abs()` calls that are not clearly floating-point math.

    Float math (e.g., `(a - b).abs()`, `x.abs()` with `f32`/`f64`/decimal literals on the line,
    or test assertions) is excluded; remaining integer/unchecked `.abs()` calls are returned as
    `path:line:snippet` entries and ratcheted.
    """
    hits: list[str] = []
    float_hint_re = re.compile(r'(\d+\.\d+|\be-\d+|f32|f64|float|sqrt|sin|cos|recall|cost|penalty|scale|rel\b|diff_f|norm|dist|eps|tol)', re.I)
    for rel in rust_files:
        if "/tests/" in rel or rel.endswith("_test.rs"):
            continue
        lines = _read_text(repo_root / rel).splitlines()
        in_test_mod = False
        for idx, raw in enumerate(lines, 1):
            if re.match(r'\s*#\[cfg\(test\)\]', raw):
                in_test_mod = True
            if in_test_mod:
                continue
            code = _strip_rust_line_comment(raw)
            if not ABS_CALL_RE.search(code):
                continue
            stripped = code.strip()
            if stripped.startswith("assert") or float_hint_re.search(code):
                continue
            hits.append(f"{rel}:{idx}")
    return hits


def collect_metrics(repo_root: Path) -> dict[str, Any]:
    all_files = _git_ls_files(repo_root)
    rust_files = [f for f in all_files if f.startswith("crates/") and f.endswith(".rs")]

    large_files: dict[str, int] = {}
    allow_count = 0
    unsafe_count = 0
    unimplemented_count = 0

    for rel in rust_files:
        text = _read_text(repo_root / rel)
        loc = text.count("\n") + (1 if text and not text.endswith("\n") else 0)
        if loc > NEW_FILE_LOC_LIMIT:
            large_files[rel] = loc

        for raw in text.splitlines():
            code = _strip_rust_line_comment(raw)
            if ALLOW_ATTR_RE.search(code):
                allow_count += 1
            unsafe_count += len(UNSAFE_SITE_RE.findall(code))
            unimplemented_count += len(UNIMPL_SITE_RE.findall(code))

    parser_path = repo_root / "crates/pgarbor-sql/src/parser.rs"
    parser_text = _read_text(parser_path) if parser_path.is_file() else ""
    parser_loc = parser_text.count("\n") + (1 if parser_text and not parser_text.endswith("\n") else 0)
    parser_nul_markers = len(re.findall(r'\\0|NUL_SENTINEL|sentinel', parser_text))

    unchecked_abs = _collect_unchecked_abs(repo_root, rust_files)
    contrib_overlap = _check_contrib_controls_overlap(repo_root)
    versions = _check_packaging_versions(repo_root)
    ffi_sync = _check_ffi_header_sync(repo_root)
    escaping_includes = _check_escaping_includes(repo_root, rust_files)
    claude_links = _check_claude_session_links(repo_root, all_files)

    return {
        "hard": {
            "escaping_includes": escaping_includes,
            "claude_session_links": claude_links,
            "ffi_header_sync": ffi_sync,
            "packaging_version_valid": versions["valid"],
            "packaging_version_error": versions["error"],
        },
        "info": {
            "packaging_canonical": versions["canonical"],
            "packaging_manifests": versions["manifests"],
            "contrib_count": contrib_overlap["contrib_count"],
            "controls_count": contrib_overlap["controls_count"],
            "parser_nul_markers": parser_nul_markers,
        },
        "ratchets": {
            "large_files": dict(sorted(large_files.items())),
            "allow_attrs": allow_count,
            "unsafe_sites": unsafe_count,
            "unimplemented_sites": unimplemented_count,
            "parser_rs_loc": parser_loc,
            "unchecked_abs_count": len(unchecked_abs),
            "unchecked_abs_files": sorted({h.split(":", 1)[0] for h in unchecked_abs}),
            "contrib_controls_overlap": len(contrib_overlap["overlap"]),
            "packaging_version_drift": versions["drift"],
        },
    }


def evaluate_against_baseline(
    metrics: dict[str, Any],
    baseline: dict[str, Any],
) -> tuple[list[str], list[str]]:
    """Return (failures, improvements) comparing current metrics to baseline."""
    failures: list[str] = []
    improvements: list[str] = []

    hard = metrics["hard"]
    if hard["escaping_includes"]:
        failures.append(
            f"workspace-escaping include_str!/include_bytes! found ({len(hard['escaping_includes'])}): "
            + ", ".join(hard["escaping_includes"][:5])
        )
    if hard["claude_session_links"]:
        failures.append(
            f"claude.ai session links found ({len(hard['claude_session_links'])}): "
            + ", ".join(hard["claude_session_links"][:5])
        )
    ffi = hard["ffi_header_sync"]
    if not ffi["ok"]:
        failures.append(
            f"include/pgarbor.h vs crates/pgarbor-ffi/src mismatch: "
            f"missing_in_rust={ffi['missing_in_rust']}, missing_in_header={ffi['missing_in_header']}"
        )
    if not hard["packaging_version_valid"]:
        failures.append(f"packaging/VERSION invalid: {hard['packaging_version_error']}")

    cur_r = metrics["ratchets"]
    base_r = baseline.get("ratchets", {})

    # Scalar ratchets (must be <= baseline).
    for key in (
        "allow_attrs",
        "unsafe_sites",
        "unimplemented_sites",
        "parser_rs_loc",
        "unchecked_abs_count",
        "contrib_controls_overlap",
    ):
        cur_val = cur_r[key]
        base_val = base_r.get(key)
        if base_val is None:
            failures.append(f"baseline missing key ratchets.{key} (current={cur_val})")
        elif cur_val > base_val:
            failures.append(f"ratchet regression: {key} increased from {base_val} to {cur_val}")
        elif cur_val < base_val:
            improvements.append(f"{key}: {base_val} -> {cur_val}")

    # Per-file LOC ratchet (> NEW_FILE_LOC_LIMIT).
    cur_large = cur_r["large_files"]
    base_large = base_r.get("large_files", {})
    for path, loc in cur_large.items():
        if path not in base_large:
            failures.append(f"new large file > {NEW_FILE_LOC_LIMIT} LOC: {path} ({loc} LOC)")
        elif loc > base_large[path]:
            failures.append(f"large file grew: {path} ({base_large[path]} -> {loc} LOC)")
        elif loc < base_large[path]:
            improvements.append(f"large_files[{path}]: {base_large[path]} -> {loc}")
    for path in sorted(set(base_large) - set(cur_large)):
        improvements.append(f"large_files[{path}]: removed from >{NEW_FILE_LOC_LIMIT} LOC list")

    # Packaging version drift list ratchet (no new drifted manifests).
    cur_drift = set(cur_r["packaging_version_drift"])
    base_drift = set(base_r.get("packaging_version_drift", []))
    new_drift = sorted(cur_drift - base_drift)
    if new_drift:
        failures.append(f"new packaging version drift: {new_drift}")
    fixed_drift = sorted(base_drift - cur_drift)
    if fixed_drift:
        improvements.append(f"packaging version drift fixed: {fixed_drift}")

    return failures, improvements


def check_monotonic_update(
    current: dict[str, Any],
    existing: dict[str, Any] | None,
    allow_increase: bool,
) -> list[str]:
    if existing is None or allow_increase:
        return []
    failures, _ = evaluate_against_baseline(current, existing)
    return failures


def _build_baseline_doc(metrics: dict[str, Any]) -> dict[str, Any]:
    return {
        "schema_version": 1,
        "new_file_loc_limit": NEW_FILE_LOC_LIMIT,
        "info": {
            "packaging_canonical": metrics["info"]["packaging_canonical"],
            "contrib_count": metrics["info"]["contrib_count"],
            "controls_count": metrics["info"]["controls_count"],
            "parser_nul_markers": metrics["info"]["parser_nul_markers"],
        },
        "ratchets": metrics["ratchets"],
    }


def _self_test() -> int:
    base = {
        "ratchets": {
            "large_files": {"crates/a.rs": 1000},
            "allow_attrs": 10,
            "unsafe_sites": 5,
            "unimplemented_sites": 20,
            "parser_rs_loc": 2000,
            "unchecked_abs_count": 3,
            "contrib_controls_overlap": 43,
            "packaging_version_drift": ["bindings/node/package.json"],
        }
    }
    good = {
        "hard": {
            "escaping_includes": [],
            "claude_session_links": [],
            "ffi_header_sync": {"ok": True, "missing_in_rust": [], "missing_in_header": []},
            "packaging_version_valid": True,
            "packaging_version_error": None,
        },
        "ratchets": {
            "large_files": {"crates/a.rs": 950},
            "allow_attrs": 9,
            "unsafe_sites": 5,
            "unimplemented_sites": 20,
            "parser_rs_loc": 1990,
            "unchecked_abs_count": 3,
            "contrib_controls_overlap": 43,
            "packaging_version_drift": ["bindings/node/package.json"],
        },
    }
    failures, improvements = evaluate_against_baseline(good, base)
    assert not failures, failures
    assert len(improvements) == 3, improvements

    bad = json.loads(json.dumps(good))
    bad["hard"]["escaping_includes"] = ["crates/x.rs:1: include_str!(\"../../../foo\")"]
    bad["ratchets"]["large_files"]["crates/new.rs"] = 850
    bad["ratchets"]["allow_attrs"] = 11
    bad["ratchets"]["packaging_version_drift"] = ["bindings/node/package.json", "editors/vscode/package.json"]
    failures, _ = evaluate_against_baseline(bad, base)
    assert len(failures) == 4, failures

    host = "claude" + ".ai"
    assert CLAUDE_SESSION_LINK_RE.search(f"https://{host}/chat/abc123")
    assert CLAUDE_SESSION_LINK_RE.search(f"https://{host}/code/session_123")
    assert not CLAUDE_SESSION_LINK_RE.search(f"Set values in {host}/code settings")

    print("check_code_health self-test: all checks passed.")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo-root", type=Path, help="Repository root (defaults to parent of scripts/)")
    parser.add_argument("--baseline", type=Path, help="Path to baseline JSON (default: scripts/code_health_baseline.json)")
    parser.add_argument("--update-baseline", action="store_true", help="Update baseline JSON (ratchet-down only unless --allow-increase)")
    parser.add_argument("--allow-increase", action="store_true", help="Allow --update-baseline to raise caps")
    parser.add_argument("--json", action="store_true", help="Emit JSON summary on stdout")
    parser.add_argument("--self-test", action="store_true", help="Run internal unit tests and exit")
    args = parser.parse_args(argv)

    if args.self_test:
        return _self_test()

    repo_root = (args.repo_root or Path(__file__).resolve().parent.parent).resolve()
    baseline_path = args.baseline or (repo_root / DEFAULT_BASELINE_PATH)
    metrics = collect_metrics(repo_root)

    existing: dict[str, Any] | None = None
    if baseline_path.is_file():
        existing = json.loads(baseline_path.read_text(encoding="utf-8"))

    if args.update_baseline:
        regressions = check_monotonic_update(metrics, existing, args.allow_increase)
        if regressions:
            print("Refusing to update baseline with regressions (use --allow-increase if intentional):", file=sys.stderr)
            for item in regressions:
                print(f"  - {item}", file=sys.stderr)
            return 1
        doc = _build_baseline_doc(metrics)
        baseline_path.write_text(json.dumps(doc, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        if args.json:
            print(json.dumps({"updated": str(baseline_path), "metrics": metrics}, indent=2, sort_keys=True))
        else:
            print(f"Updated baseline: {baseline_path}")
        return 0

    if existing is None:
        print(f"ERROR: baseline file not found: {baseline_path}", file=sys.stderr)
        return 2

    failures, improvements = evaluate_against_baseline(metrics, existing)

    if args.json:
        print(json.dumps({
            "ok": not failures,
            "failures": failures,
            "improvements": improvements,
            "metrics": metrics,
        }, indent=2, sort_keys=True))
    else:
        r = metrics["ratchets"]
        ffi = metrics["hard"]["ffi_header_sync"]
        print(
            "code-health metrics: "
            f"large_files={len(r['large_files'])} "
            f"allow_attrs={r['allow_attrs']} "
            f"unsafe_sites={r['unsafe_sites']} "
            f"unimplemented_sites={r['unimplemented_sites']} "
            f"parser_rs_loc={r['parser_rs_loc']} "
            f"unchecked_abs={r['unchecked_abs_count']} "
            f"contrib_overlap={r['contrib_controls_overlap']} "
            f"ffi_syms={ffi['header_count']}/{ffi['rust_count']} "
            f"version_drift={len(r['packaging_version_drift'])}"
        )
        if improvements:
            print("Ratchet improvements available (run --update-baseline to tighten):")
            for item in improvements:
                print(f"  - {item}")
        if failures:
            print("CODE HEALTH GATE FAILED:", file=sys.stderr)
            for item in failures:
                print(f"  - {item}", file=sys.stderr)
        else:
            print("code-health gate: PASS")

    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main())
