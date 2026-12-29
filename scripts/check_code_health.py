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
    r'\b(?:const\s+)?(?:char|int|void|bool|double|size_t|int32_t|int64_t|uint32_t|uint64_t)\s*\**\s*(pga(?:rbor)?_[A-Za-z0-9_]+)\s*\(',
)
RUST_FFI_FN_RE = re.compile(
    r'#\[(?:unsafe\()?no_mangle\)?\]\s*(?:#\[[^\]]*\]\s*)*pub\s+(?:unsafe\s+)?extern\s+"C"\s+fn\s+(pga(?:rbor)?_[A-Za-z0-9_]+)\s*\(',
    re.DOTALL,
)
ALLOW_ATTR_RE = re.compile(r'#!?\[allow\(')
ATTR_ALLOW_START_RE = re.compile(r'#!?\[\s*(allow|cfg_attr)\s*\(')
ALLOW_CALL_RE = re.compile(r'\ballow\s*\(')
ALLOW_REASON_ITEM_RE = re.compile(r'^reason\s*=')
LARGE_FN_LOC_LIMIT = 250
RUST_FN_DEF_RE = re.compile(r'(?<!\.)(?<!::)\bfn\s+([A-Za-z_][A-Za-z0-9_]*)\s*(?:<|\()')
RUST_NON_CODE_RE = re.compile(
    r'//[^\n]*'
    r'|/\*.*?\*/'
    r'|b?r(#*)".*?"\1'
    r'|b?"(?:\\.|[^"\\])*"'
    r"|'(?:\\.|[^'\\])'",
    re.DOTALL,
)
RUST_COMMENT_OR_STRING_RE = re.compile(
    r'(//[^\n]*|/\*.*?\*/)'
    r'|(b?r(#*)".*?"\3|b?"(?:\\.|[^"\\])*"|\'(?:\\.|[^\'\\])\')',
    re.DOTALL,
)
CFG_TEST_RE = re.compile(r'#\[\s*cfg\s*\(\s*test\s*\)\s*\]')
PARSER_NUL_RE = re.compile(r'\\0(?![0-9])|\\x00|\\u\{0+\}|char::from\(\s*0\s*\)|NUL_SENTINEL|sentinel')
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
            ".swift", ".java", ".rb", ".php", ".cs", ".csproj", ".gemspec",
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
    # Strip C block and line comments so prose examples do not trigger matches.
    header_clean = re.sub(r'//[^\n]*|/\*.*?\*/', '', header_text, flags=re.S)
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
        "bindings/wasm/package.json",
        "bindings/testcontainers/node/package.json",
        "bindings/php/composer.json",
        "editors/vscode/package.json",
        "plugins/pgarbor/plugin.json",
        "plugins/pgarbor/.claude-plugin/plugin.json",
    ):
        p = repo_root / rel
        if p.is_file():
            try:
                val = json.loads(_read_text(p)).get("version")
                manifests[rel] = str(val) if val is not None else None
            except json.JSONDecodeError:
                manifests[rel] = None

    # bindings/ruby/pgarbor.gemspec
    gemspec = repo_root / "bindings/ruby/pgarbor.gemspec"
    if gemspec.is_file():
        m = re.search(r'''(?m)^\s*spec\.version\s*=\s*['"]([^'"]+)['"]''', _read_text(gemspec))
        manifests["bindings/ruby/pgarbor.gemspec"] = m.group(1) if m else None

    # bindings/ruby/lib/pgarbor.rb
    ruby_lib = repo_root / "bindings/ruby/lib/pgarbor.rb"
    if ruby_lib.is_file():
        m = re.search(r'''(?m)^\s*VERSION\s*=\s*['"]([^'"]+)['"]''', _read_text(ruby_lib))
        manifests["bindings/ruby/lib/pgarbor.rb"] = m.group(1) if m else None

    # bindings/dotnet/PGArbor.csproj
    csproj = repo_root / "bindings/dotnet/PGArbor.csproj"
    if csproj.is_file():
        m = re.search(r'<Version>\s*([^<\s]+)\s*</Version>', _read_text(csproj))
        manifests["bindings/dotnet/PGArbor.csproj"] = m.group(1) if m else None

    # packaging/install.sh DEFAULT_VERSION
    install_sh = repo_root / "packaging/install.sh"
    if install_sh.is_file():
        m = re.search(r'(?m)^DEFAULT_VERSION="v?([^"]+)"', _read_text(install_sh))
        manifests["packaging/install.sh"] = m.group(1) if m else None

    pep440 = canonical
    m_pre = re.fullmatch(r"([0-9]+[.][0-9]+[.][0-9]+)-pre-alpha[.]([1-9][0-9]*)", canonical)
    if m_pre:
        pep440 = f"{m_pre.group(1)}a{m_pre.group(2)}"

    rubygems = canonical
    m_rb_pre = re.fullmatch(r"([0-9]+[.][0-9]+[.][0-9]+)-pre-([0-9A-Za-z.-]+)", canonical)
    if m_rb_pre:
        rubygems = f"{m_rb_pre.group(1)}.pre.{m_rb_pre.group(2).replace('-', '.')}"
    elif "-" in canonical:
        rubygems = canonical.replace("-", ".pre.")

    def _expected_version(rel: str) -> str:
        if rel == "bindings/python/pyproject.toml":
            return pep440
        if rel in ("bindings/ruby/pgarbor.gemspec", "bindings/ruby/lib/pgarbor.rb"):
            return rubygems
        return canonical

    drift = sorted(k for k, v in manifests.items() if v != _expected_version(k))
    return {
        "valid": valid,
        "canonical": canonical,
        "error": None if valid else f"invalid semver-like version: {canonical!r}",
        "manifests": manifests,
        "drift": drift,
    }


def _strip_rust_non_code(text: str) -> str:
    """Replace Rust comments, strings, and char literals with spaces while preserving line numbers."""
    return RUST_NON_CODE_RE.sub(lambda m: "".join("\n" if ch == "\n" else " " for ch in m.group(0)), text)


def _strip_rust_comments_keep_strings(text: str) -> str:
    """Replace Rust comments with spaces while preserving strings, chars, and line numbers."""
    def _repl(m: re.Match[str]) -> str:
        if m.group(1) is not None:
            return "".join("\n" if ch == "\n" else " " for ch in m.group(1))
        return m.group(2)

    return RUST_COMMENT_OR_STRING_RE.sub(_repl, text)


def _strip_cfg_test_blocks(text: str) -> str:
    """Blank out `#[cfg(test)]` items using brace/semicolon depth so later production code stays visible."""
    clean = _strip_rust_non_code(text)
    if not CFG_TEST_RE.search(clean):
        return text
    out = list(text)
    n = len(clean)
    pos = 0
    while True:
        m = CFG_TEST_RE.search(clean, pos)
        if not m:
            break
        start = m.start()
        idx = m.end()
        # Skip whitespace and any stacked attributes following `#[cfg(test)]`.
        while idx < n:
            if clean[idx].isspace():
                idx += 1
            elif clean[idx:idx + 2] == "#[":
                depth = 1
                idx += 2
                while idx < n and depth > 0:
                    if clean[idx] == "[":
                        depth += 1
                    elif clean[idx] == "]":
                        depth -= 1
                    idx += 1
            else:
                break
        paren = 0
        bracket = 0
        brace = 0
        end = n
        while idx < n:
            ch = clean[idx]
            if ch == "(":
                paren += 1
            elif ch == ")":
                paren = max(0, paren - 1)
            elif ch == "[":
                bracket += 1
            elif ch == "]":
                bracket = max(0, bracket - 1)
            elif ch == "{":
                brace += 1
                if paren == 0 and bracket == 0 and brace == 1:
                    idx += 1
                    while idx < n and brace > 0:
                        if clean[idx] == "{":
                            brace += 1
                        elif clean[idx] == "}":
                            brace -= 1
                        idx += 1
                    # Consume optional trailing `;` after brace-initialized const/static/struct.
                    j = idx
                    while j < n and clean[j].isspace():
                        j += 1
                    if j < n and clean[j] == ";":
                        idx = j + 1
                    end = idx
                    break
            elif ch == "}":
                brace = max(0, brace - 1)
            elif ch == ";" and paren == 0 and bracket == 0 and brace == 0:
                end = idx + 1
                break
            idx += 1
        for k in range(start, end):
            if out[k] != "\n":
                out[k] = " "
        pos = end
    return "".join(out)


def _extract_balanced_parens(text: str, open_idx: int) -> tuple[str, int] | None:
    """Given index of `(`, return `(inner_text, index_after_close_paren)`."""
    if open_idx < 0 or open_idx >= len(text) or text[open_idx] != "(":
        return None
    depth = 1
    p = open_idx + 1
    n = len(text)
    while p < n and depth > 0:
        if text[p] == "(":
            depth += 1
        elif text[p] == ")":
            depth -= 1
        p += 1
    if depth != 0:
        return None
    return text[open_idx + 1:p - 1], p


def _collect_large_functions(repo_root: Path, rust_files: list[str]) -> dict[str, int]:
    """Collect non-test Rust functions >= LARGE_FN_LOC_LIMIT lines (disambiguating duplicates)."""
    large: dict[str, int] = {}
    for rel in rust_files:
        if "/tests/" in rel or rel.endswith("_test.rs"):
            continue
        raw = _strip_cfg_test_blocks(_read_text(repo_root / rel))
        clean = _strip_rust_non_code(raw)
        n = len(clean)
        per_file_counts: dict[str, int] = {}
        for m in RUST_FN_DEF_RE.finditer(clean):
            p = m.end() - 1
            # Reject type-syntax forms: after optional generics `<...>`, a real fn def must have `(`.
            if clean[p] == "<":
                angle = 1
                p += 1
                while p < n and angle > 0:
                    if clean[p] == "<":
                        angle += 1
                    elif clean[p] == ">":
                        angle -= 1
                    p += 1
                if angle != 0:
                    continue
                while p < n and clean[p].isspace():
                    p += 1
                if p >= n or clean[p] != "(":
                    continue
            paren = 0
            angle = 0
            body = -1
            while p < n:
                ch = clean[p]
                if ch == "(":
                    paren += 1
                elif ch == ")":
                    paren = max(0, paren - 1)
                elif ch == "<" and paren == 0:
                    angle += 1
                elif ch == ">" and paren == 0 and angle > 0:
                    angle -= 1
                elif paren == 0 and angle == 0:
                    if ch == ";":
                        break
                    if ch == "{":
                        body = p
                        break
                p += 1
            if body == -1:
                continue
            depth = 1
            q = body + 1
            while q < n and depth > 0:
                ch = clean[q]
                if ch == "{":
                    depth += 1
                elif ch == "}":
                    depth -= 1
                q += 1
            if depth != 0:
                continue
            start_line = clean.count("\n", 0, m.start()) + 1
            end_line = clean.count("\n", 0, q - 1) + 1
            loc = end_line - start_line + 1
            if loc >= LARGE_FN_LOC_LIMIT:
                name = m.group(1)
                occ = per_file_counts.get(name, 0) + 1
                per_file_counts[name] = occ
                key = f"{rel}::{name}" if occ == 1 else f"{rel}::{name}#{occ}"
                large[key] = loc
    return dict(sorted(large.items()))


def _extract_allow_lints_from_body(body: str) -> list[str]:
    lints: list[str] = []
    for item in body.split(","):
        lint = item.strip()
        if not lint or ALLOW_REASON_ITEM_RE.match(lint):
            continue
        lints.append(lint)
    return lints


def _collect_allow_attrs_by_lint_text(text: str, counts: dict[str, int]) -> None:
    clean = _strip_rust_non_code(text)
    n = len(clean)
    pos = 0
    while True:
        m = ATTR_ALLOW_START_RE.search(clean, pos)
        if not m:
            break
        kind = m.group(1)
        bracket_start = clean.index("[", m.start())
        bdepth = 1
        end = bracket_start + 1
        while end < n and bdepth > 0:
            if clean[end] == "[":
                bdepth += 1
            elif clean[end] == "]":
                bdepth -= 1
            end += 1
        pos = end
        if kind == "allow":
            parsed = _extract_balanced_parens(clean, m.end() - 1)
            if parsed is not None:
                for lint in _extract_allow_lints_from_body(parsed[0]):
                    counts[lint] = counts.get(lint, 0) + 1
        else:
            # #[cfg_attr(..., allow(...), allow(...))]
            inner = clean[m.end() - 1:end - 1]
            apos = 0
            while True:
                am = ALLOW_CALL_RE.search(inner, apos)
                if not am:
                    break
                parsed = _extract_balanced_parens(inner, am.end() - 1)
                if parsed is None:
                    break
                for lint in _extract_allow_lints_from_body(parsed[0]):
                    counts[lint] = counts.get(lint, 0) + 1
                apos = parsed[1]


def _collect_allow_attrs_by_lint(repo_root: Path, rust_files: list[str]) -> dict[str, int]:
    """Count `#[allow(...)]`, `#![allow(...)]`, and `#[cfg_attr(..., allow(...))]` per lint name."""
    counts: dict[str, int] = {}
    for rel in rust_files:
        _collect_allow_attrs_by_lint_text(_read_text(repo_root / rel), counts)
    return dict(sorted(counts.items()))


def _collect_guc_wiring(repo_root: Path, rust_files: list[str]) -> dict[str, int]:
    """Report wired vs unwired `GUC_DEFS` entries (exact quoted literal in non-test Rust)."""
    table_path = repo_root / "crates/pgarbor/src/guc_table.rs"
    if not table_path.is_file():
        return {"total": 0, "wired": 0, "unwired": 0}
    guc_names = re.findall(r'name:\s*"([^"]+)"', _read_text(table_path))
    skip_files = {"crates/pgarbor/src/guc_table.rs", "crates/pgarbor-types/src/guc_flags.rs"}
    quoted_lower: set[str] = set()
    quoted_re = re.compile(r'"([A-Za-z_][A-Za-z0-9_]*)"')
    for rel in rust_files:
        if rel in skip_files or "/tests/" in rel or rel.endswith("_test.rs"):
            continue
        text = _strip_cfg_test_blocks(_read_text(repo_root / rel))
        for tok in quoted_re.findall(text):
            quoted_lower.add(tok.lower())
    wired = sum(1 for name in guc_names if name.lower() in quoted_lower)
    return {"total": len(guc_names), "wired": wired, "unwired": len(guc_names) - wired}


def _collect_unchecked_abs(repo_root: Path, rust_files: list[str]) -> list[str]:
    """Collect non-test `.abs()` calls that are not clearly floating-point math.

    Float math (e.g., `f32`/`f64`/decimal literals on the line, trig/sqrt calls,
    or test assertions) is excluded; remaining integer/unchecked `.abs()` calls are returned as
    `path:line` entries and ratcheted.
    """
    hits: list[str] = []
    float_hint_re = re.compile(r'(\d+\.\d+|\be-\d+|f32|f64|float|sqrt|sin|cos|recall|penalty|diff_f|eps|tol)', re.I)
    for rel in rust_files:
        if "/tests/" in rel or rel.endswith("_test.rs"):
            continue
        raw = _strip_cfg_test_blocks(_read_text(repo_root / rel))
        clean = _strip_rust_non_code(raw)
        for idx, (raw_line, clean_line) in enumerate(zip(raw.splitlines(), clean.splitlines()), 1):
            if not ABS_CALL_RE.search(clean_line):
                continue
            code = _strip_rust_line_comment(raw_line)
            if code.strip().startswith("assert") or float_hint_re.search(code):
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
    parser_nul_markers = sum(
        len(PARSER_NUL_RE.findall(_strip_rust_comments_keep_strings(_strip_cfg_test_blocks(_read_text(repo_root / rel)))))
        for rel in rust_files
        if rel.startswith("crates/pgarbor-sql/src/parser") and rel.endswith(".rs")
    )

    large_functions = _collect_large_functions(repo_root, rust_files)
    allow_attrs_by_lint = _collect_allow_attrs_by_lint(repo_root, rust_files)
    guc_wiring = _collect_guc_wiring(repo_root, rust_files)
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
            "guc_wiring": guc_wiring,
        },
        "ratchets": {
            "large_files": dict(sorted(large_files.items())),
            "large_functions": large_functions,
            "allow_attrs": allow_count,
            "allow_attrs_by_lint": allow_attrs_by_lint,
            "unsafe_sites": unsafe_count,
            "unimplemented_sites": unimplemented_count,
            "parser_rs_loc": parser_loc,
            "parser_nul_markers": parser_nul_markers,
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
        "parser_nul_markers",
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

    # Per-function LOC ratchet (>= LARGE_FN_LOC_LIMIT).
    if "large_functions" not in base_r:
        failures.append(f"baseline missing key ratchets.large_functions (current={len(cur_r['large_functions'])})")
    else:
        cur_fns = cur_r["large_functions"]
        base_fns = base_r["large_functions"]
        for fn_key, loc in cur_fns.items():
            if fn_key not in base_fns:
                failures.append(f"new large function >= {LARGE_FN_LOC_LIMIT} LOC: {fn_key} ({loc} LOC)")
            elif loc > base_fns[fn_key]:
                failures.append(f"large function grew: {fn_key} ({base_fns[fn_key]} -> {loc} LOC)")
            elif loc < base_fns[fn_key]:
                improvements.append(f"large_functions[{fn_key}]: {base_fns[fn_key]} -> {loc}")
        for fn_key in sorted(set(base_fns) - set(cur_fns)):
            improvements.append(f"large_functions[{fn_key}]: removed from >={LARGE_FN_LOC_LIMIT} LOC list")

    # Per-lint #[allow(...)] ratchet.
    if "allow_attrs_by_lint" not in base_r:
        failures.append(f"baseline missing key ratchets.allow_attrs_by_lint (current={len(cur_r['allow_attrs_by_lint'])})")
    else:
        cur_allow = cur_r["allow_attrs_by_lint"]
        base_allow = base_r["allow_attrs_by_lint"]
        for lint, cnt in cur_allow.items():
            if lint not in base_allow:
                failures.append(f"new #[allow({lint})] lint introduced ({cnt})")
            elif cnt > base_allow[lint]:
                failures.append(f"#[allow({lint})] grew: {base_allow[lint]} -> {cnt}")
            elif cnt < base_allow[lint]:
                improvements.append(f"allow_attrs_by_lint[{lint}]: {base_allow[lint]} -> {cnt}")
        for lint in sorted(set(base_allow) - set(cur_allow)):
            improvements.append(f"allow_attrs_by_lint[{lint}]: removed (was {base_allow[lint]})")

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
    return [f for f in failures if not f.startswith("baseline missing key ")]


def _build_baseline_doc(metrics: dict[str, Any]) -> dict[str, Any]:
    return {
        "schema_version": 1,
        "new_file_loc_limit": NEW_FILE_LOC_LIMIT,
        "large_fn_loc_limit": LARGE_FN_LOC_LIMIT,
        "info": {
            "packaging_canonical": metrics["info"]["packaging_canonical"],
            "contrib_count": metrics["info"]["contrib_count"],
            "controls_count": metrics["info"]["controls_count"],
            "guc_wiring": metrics["info"]["guc_wiring"],
        },
        "ratchets": metrics["ratchets"],
    }


def _self_test() -> int:
    base = {
        "ratchets": {
            "large_files": {"crates/a.rs": 1000},
            "large_functions": {"crates/a.rs::big": 300},
            "allow_attrs": 10,
            "allow_attrs_by_lint": {"dead_code": 2, "unused_variables": 8},
            "unsafe_sites": 5,
            "unimplemented_sites": 20,
            "parser_rs_loc": 2000,
            "parser_nul_markers": 100,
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
            "large_functions": {"crates/a.rs::big": 280},
            "allow_attrs": 9,
            "allow_attrs_by_lint": {"dead_code": 2, "unused_variables": 7},
            "unsafe_sites": 5,
            "unimplemented_sites": 20,
            "parser_rs_loc": 1990,
            "parser_nul_markers": 95,
            "unchecked_abs_count": 3,
            "contrib_controls_overlap": 43,
            "packaging_version_drift": ["bindings/node/package.json"],
        },
    }
    failures, improvements = evaluate_against_baseline(good, base)
    assert not failures, failures
    assert len(improvements) == 6, improvements

    bad = json.loads(json.dumps(good))
    bad["hard"]["escaping_includes"] = ["crates/x.rs:1: include_str!(\"../../../foo\")"]
    bad["ratchets"]["large_files"]["crates/new.rs"] = 850
    bad["ratchets"]["large_functions"]["crates/new.rs::huge"] = 260
    bad["ratchets"]["allow_attrs"] = 11
    bad["ratchets"]["allow_attrs_by_lint"]["unused_imports"] = 1
    bad["ratchets"]["parser_nul_markers"] = 105
    bad["ratchets"]["packaging_version_drift"] = ["bindings/node/package.json", "editors/vscode/package.json"]
    failures, _ = evaluate_against_baseline(bad, base)
    assert len(failures) == 7, failures

    host = "claude" + ".ai"
    assert CLAUDE_SESSION_LINK_RE.search(f"https://{host}/chat/abc123")
    assert CLAUDE_SESSION_LINK_RE.search(f"https://{host}/code/session_123")
    assert not CLAUDE_SESSION_LINK_RE.search(f"Set values in {host}/code settings")

    # Brace-depth #[cfg(test)] stripping keeps production code after inline test blocks.
    sample_rs = (
        "#[cfg(test)]\n"
        "mod tests {\n"
        "    fn t() { let _ = \"}\"; }\n"
        "}\n"
        "pub fn prod() { let _ = 1; }\n"
    )
    stripped_rs = _strip_cfg_test_blocks(sample_rs)
    assert "fn t()" not in stripped_rs
    assert "pub fn prod()" in stripped_rs

    # #[allow(..., reason = "...")] and #[cfg_attr(..., allow(...))] parsing.
    allow_counts: dict[str, int] = {}
    _collect_allow_attrs_by_lint_text(
        '#[allow(dead_code, reason = "kept, for later")]\n'
        '#[cfg_attr(target_family = "wasm", allow(unused_mut))]\n'
        '#[cfg_attr(all(unix, not(miri)), allow(unused_imports), allow(unused_variables))]\n',
        allow_counts,
    )
    assert allow_counts == {
        "dead_code": 1,
        "unused_mut": 1,
        "unused_imports": 1,
        "unused_variables": 1,
    }, allow_counts

    # FFI header sync regex ignores // comments and supports extended return types.
    hdr_sample = "// int pga_commented(void);\nsize_t pga_sz(void);\nint32_t pga_i32(void);\nint64_t pga_i64(void);\nbool pga_b(void);\ndouble pga_d(void);\n"
    hdr_clean = re.sub(r'//[^\n]*|/\*.*?\*/', '', hdr_sample, flags=re.S)
    assert set(HEADER_FN_RE.findall(hdr_clean)) == {"pga_sz", "pga_i32", "pga_i64", "pga_b", "pga_d"}

    # Parser NUL marker matcher skips comments and #[cfg(test)], matches \x00, '\u{0}', char::from(0).
    nul_sample = (
        "// \"\\0comment\"\n"
        "#[cfg(test)] fn test_only() { let _ = \"\\0test\"; }\n"
        "const A: &str = \"\\x00a\";\n"
        "const B: char = '\\u{0}';\n"
        "const C: char = char::from(0);\n"
    )
    assert len(PARSER_NUL_RE.findall(_strip_rust_comments_keep_strings(_strip_cfg_test_blocks(nul_sample)))) == 3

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
        info = metrics["info"]
        ffi = metrics["hard"]["ffi_header_sync"]
        gw = info["guc_wiring"]
        print(
            "code-health metrics: "
            f"large_files={len(r['large_files'])} "
            f"large_fns={len(r['large_functions'])} "
            f"allow_attrs={r['allow_attrs']} "
            f"allow_lints={len(r['allow_attrs_by_lint'])} "
            f"unsafe_sites={r['unsafe_sites']} "
            f"unimplemented_sites={r['unimplemented_sites']} "
            f"parser_rs_loc={r['parser_rs_loc']} "
            f"parser_nul={r['parser_nul_markers']} "
            f"unchecked_abs={r['unchecked_abs_count']} "
            f"contrib_overlap={r['contrib_controls_overlap']} "
            f"guc_wired={gw['wired']}/{gw['total']} "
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
