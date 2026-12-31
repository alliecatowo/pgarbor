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
NEW_FILE_LOC_LIMIT = 700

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
ATTR_ALLOW_START_RE = re.compile(r'#!?\[\s*(allow|cfg_attr)\s*\(')
ALLOW_CALL_RE = re.compile(r'\ballow\s*\(')
ALLOW_REASON_ITEM_RE = re.compile(r'^reason\s*=')
LARGE_FN_LOC_LIMIT = 250
RUST_FN_DEF_RE = re.compile(r'(?<!\.)(?<!::)\bfn\s+([A-Za-z_][A-Za-z0-9_]*)\s*(?:<|\()')
CFG_ATTR_START_RE = re.compile(r'#\[\s*cfg\s*\(')
IDENT_RE = re.compile(r'[A-Za-z_][A-Za-z0-9_]*')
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


def _check_escaping_includes(
    repo_root: Path,
    rust_files: list[str],
    *,
    rs_cache: dict[str, tuple[str, str, str, str]] | None = None,
) -> list[str]:
    violations: list[str] = []
    for rel in rust_files:
        text = rs_cache[rel][0] if rs_cache and rel in rs_cache else _read_text(repo_root / rel)
        for m in INCLUDE_MACRO_RE.finditer(text):
            arg = m.group(1)
            if "../../../" in arg:
                line_no = text.count("\n", 0, m.start()) + 1
                violations.append(f"{rel}:{line_no}: workspace-escaping include macro: {m.group(0).strip()}")
    return violations


def _check_claude_session_links(
    repo_root: Path,
    all_files: list[str],
    *,
    rs_cache: dict[str, tuple[str, str, str, str]] | None = None,
) -> list[str]:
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
        text = rs_cache[rel][0] if rs_cache and rel in rs_cache else _read_text(repo_root / rel)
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


def _is_test_file(rel: str) -> bool:
    return "/tests/" in rel or rel.endswith("_test.rs") or rel.endswith("_tests.rs")


def _extract_toml_section_value(text: str, section: str, key: str) -> str | None:
    header_re = re.compile(rf'(?m)^\[{re.escape(section)}\]\s*(?:#.*)?$')
    m = header_re.search(text)
    if not m:
        return None
    rest = text[m.end():]
    next_sec = re.search(r'(?m)^\[', rest)
    body = rest[:next_sec.start()] if next_sec else rest
    val_re = re.compile(rf'(?m)^{re.escape(key)}\s*=\s*"([^"]+)"\s*(?:#.*)?$')
    vm = val_re.search(body)
    return vm.group(1) if vm else None


def _check_packaging_versions(repo_root: Path) -> dict[str, Any]:
    version_file = repo_root / "packaging/VERSION"
    if not version_file.is_file():
        return {"valid": False, "canonical": None, "error": "packaging/VERSION missing", "manifests": {}, "drift": ["packaging/VERSION missing"]}

    canonical = version_file.read_text(encoding="utf-8").strip()
    valid = bool(SEMVER_RE.match(canonical))
    manifests: dict[str, str | None] = {}

    # Cargo.toml [workspace.package].version (section-bounded)
    cargo_toml = repo_root / "Cargo.toml"
    if cargo_toml.is_file():
        manifests["Cargo.toml"] = _extract_toml_section_value(_read_text(cargo_toml), "workspace.package", "version")

    # bindings/python/pyproject.toml [project].version (section-bounded)
    pyproj = repo_root / "bindings/python/pyproject.toml"
    if pyproj.is_file():
        manifests["bindings/python/pyproject.toml"] = _extract_toml_section_value(_read_text(pyproj), "project", "version")

    # JSON manifests.
    # NOTE: bindings/php/composer.json is intentionally exempt because Packagist/Composer
    # derives package versions from Git tags and recommends omitting "version".
    for rel in (
        "bindings/node/package.json",
        "bindings/wasm/package.json",
        "bindings/testcontainers/node/package.json",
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


def _blank_preserving_newlines(segment: str) -> str:
    return "".join("\n" if ch == "\n" else " " for ch in segment)


def _match_char_literal_end(text: str, start: int) -> int | None:
    """If `text[start:]` begins a Rust char literal (starting at `'`), return index after closing `'`."""
    n = len(text)
    if start >= n or text[start] != "'":
        return None
    i = start + 1
    if i >= n:
        return None
    if text[i] == "\\":
        i += 1
        if i >= n:
            return None
        esc = text[i]
        if esc == "x":
            if i + 3 < n and all(c in "0123456789abcdefABCDEF" for c in text[i + 1:i + 3]) and text[i + 3] == "'":
                return i + 4
            return None
        if esc == "u" and i + 1 < n and text[i + 1] == "{":
            j = i + 2
            hex_count = 0
            while j < n and (text[j] in "0123456789abcdefABCDEF_"):
                if text[j] != "_":
                    hex_count += 1
                j += 1
            if hex_count >= 1 and j + 1 < n and text[j] == "}" and text[j + 1] == "'":
                return j + 2
            return None
        if i + 1 < n and text[i + 1] == "'":
            return i + 2
        return None
    if text[i] != "'" and i + 1 < n and text[i + 1] == "'":
        return i + 2
    return None


_RUST_TOK_RE = re.compile(
    r'//|/\*|(?<![A-Za-z0-9_])(?:br|cr|r)#*"|(?<![A-Za-z0-9_])(?:b|c)"|"|(?<![A-Za-z0-9_])b\'|\''
)
_BLOCK_COMMENT_STEP_RE = re.compile(r'/\*|\*/')
_STR_STEP_RE = re.compile(r'["\\]')


def _scan_rust_tokens(text: str, *, blank_strings: bool) -> str:
    """Single-pass Rust lexer supporting nested `/* */` comments, raw strings, and `\\x`/`\\u` escapes."""
    if not _RUST_TOK_RE.search(text):
        return text
    out: list[str] = []
    n = len(text)
    i = 0
    search_tok = _RUST_TOK_RE.search
    search_bc = _BLOCK_COMMENT_STEP_RE.search
    search_str = _STR_STEP_RE.search
    while i < n:
        m = search_tok(text, i)
        if not m:
            out.append(text[i:])
            break
        start = m.start()
        if start > i:
            out.append(text[i:start])
        tok = m.group(0)
        # Line comment: // ... \n
        if tok == "//":
            j = text.find("\n", start + 2)
            end = n if j == -1 else j
            out.append(" " * (end - start))
            i = end
            continue
        # Nested block comment: /* /* ... */ */
        if tok == "/*":
            depth = 1
            j = start + 2
            while j < n and depth > 0:
                bm = search_bc(text, j)
                if not bm:
                    j = n
                    break
                if bm.group(0) == "/*":
                    depth += 1
                else:
                    depth -= 1
                j = bm.end()
            out.append(_blank_preserving_newlines(text[start:j]))
            i = j
            continue
        # Raw string: r#"..."#, br#"..."#, cr#"..."#
        if tok.endswith('"') and (tok.startswith("r") or tok.startswith("br") or tok.startswith("cr")):
            hashes = tok.count("#")
            closing = '"' + ("#" * hashes)
            end_pos = text.find(closing, m.end())
            end = n if end_pos == -1 else end_pos + len(closing)
            seg = text[start:end]
            out.append(_blank_preserving_newlines(seg) if blank_strings else seg)
            i = end
            continue
        # Normal / byte / c-string: "...", b"...", c"..."
        if tok.endswith('"'):
            j = m.end()
            while j < n:
                sm = search_str(text, j)
                if not sm:
                    j = n
                    break
                if sm.group(0) == "\\":
                    j = sm.start() + 2
                else:
                    j = sm.end()
                    break
            end = min(j, n)
            seg = text[start:end]
            out.append(_blank_preserving_newlines(seg) if blank_strings else seg)
            i = end
            continue
        # Byte char literal b'...' or char literal '...'
        char_quote = m.end() - 1
        end = _match_char_literal_end(text, char_quote)
        if end is not None:
            seg = text[start:end]
            out.append(_blank_preserving_newlines(seg) if blank_strings else seg)
            i = end
            continue
        out.append(tok)
        i = m.end()
    return "".join(out)


def _strip_rust_non_code(text: str) -> str:
    """Replace Rust comments, strings, and char literals with spaces while preserving line numbers."""
    return _scan_rust_tokens(text, blank_strings=True)


def _strip_rust_comments_keep_strings(text: str) -> str:
    """Replace Rust comments with spaces while preserving strings, chars, and line numbers."""
    return _scan_rust_tokens(text, blank_strings=False)


def _split_top_level_commas(expr: str) -> list[str]:
    parts: list[str] = []
    paren = 0
    start = 0
    for idx, ch in enumerate(expr):
        if ch == "(":
            paren += 1
        elif ch == ")":
            paren = max(0, paren - 1)
        elif ch == "," and paren == 0:
            item = expr[start:idx].strip()
            if item:
                parts.append(item)
            start = idx + 1
    tail = expr[start:].strip()
    if tail:
        parts.append(tail)
    return parts


def _is_cfg_test_predicate(expr: str) -> bool:
    s = expr.strip()
    if s == "test":
        return True
    if s.startswith("all("):
        parsed = _extract_balanced_parens(s, 3)
        if parsed is not None and parsed[1] == len(s):
            return any(_is_cfg_test_predicate(arg) for arg in _split_top_level_commas(parsed[0]))
    if s.startswith("any("):
        parsed = _extract_balanced_parens(s, 3)
        if parsed is not None and parsed[1] == len(s):
            args = _split_top_level_commas(parsed[0])
            return bool(args) and all(_is_cfg_test_predicate(arg) for arg in args)
    return False


def _skip_ws(clean: str, idx: int) -> int:
    n = len(clean)
    while idx < n and clean[idx].isspace():
        idx += 1
    return idx


def _consume_balanced_braces(clean: str, open_idx: int) -> int:
    n = len(clean)
    depth = 1
    idx = open_idx + 1
    while idx < n and depth > 0:
        ch = clean[idx]
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
        idx += 1
    return idx


def _prev_non_ws_two(clean: str, idx: int) -> str:
    j = idx - 1
    while j >= 0 and clean[j].isspace():
        j -= 1
    if j >= 1:
        return clean[j - 1:j + 1]
    return ""


def _prev_is_macro_bang(clean: str, idx: int) -> bool:
    j = idx - 1
    while j >= 0 and clean[j].isspace():
        j -= 1
    if j < 0 or clean[j] != "!":
        return False
    k = j - 1
    while k >= 0 and clean[k].isspace():
        k -= 1
    return k >= 0 and (clean[k].isalnum() or clean[k] == "_")


def _consume_control_flow_block(clean: str, scan: int, kw: str) -> int:
    """Consume a control-flow statement (`if`/`else`/`while`/`for`/`loop`/`match`), including `else if` chains."""
    n = len(clean)
    idx = scan
    allow_else = kw in ("if", "else")
    cur_kw = kw
    if kw == "else":
        after_else = _skip_ws(clean, scan + len("else"))
        im = IDENT_RE.match(clean, after_else)
        if im and im.group(0) == "if":
            idx = im.end()
            cur_kw = "if"
        else:
            idx = after_else
            allow_else = False
            cur_kw = ""
    elif kw in ("if", "while", "for"):
        idx = scan + len(kw)
    while True:
        paren = 0
        bracket = 0
        brace = 0
        in_let_pat = False
        in_for_pat = cur_kw == "for"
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
            elif paren == 0 and bracket == 0 and brace == 0:
                if cur_kw in ("if", "while") and not in_let_pat and ch == "l":
                    prev = clean[idx - 1] if idx > 0 else ""
                    if prev != "#" and not (prev.isalnum() or prev == "_"):
                        lm = IDENT_RE.match(clean, idx)
                        if lm and lm.group(0) == "let":
                            in_let_pat = True
                            idx = lm.end()
                            continue
                if in_for_pat and ch == "i":
                    prev = clean[idx - 1] if idx > 0 else ""
                    if prev != "#" and not (prev.isalnum() or prev == "_"):
                        inm = IDENT_RE.match(clean, idx)
                        if inm and inm.group(0) == "in":
                            in_for_pat = False
                            idx = inm.end()
                            continue
                if in_let_pat and ch == "=":
                    prev = clean[idx - 1] if idx > 0 else ""
                    nxt = clean[idx + 1] if idx + 1 < n else ""
                    if prev not in ("=", "!", "<", ">") and nxt not in ("=", ">"):
                        in_let_pat = False
                        idx += 1
                        continue
                if ch == "{":
                    if in_let_pat or in_for_pat:
                        idx = _consume_balanced_braces(clean, idx)
                        continue
                    end = _consume_balanced_braces(clean, idx)
                    break
                if ch == "}":
                    return idx
                if ch == ";":
                    return idx + 1
            elif ch == "{":
                brace += 1
            elif ch == "}":
                brace = max(0, brace - 1)
            idx += 1
        if allow_else:
            tail = _skip_ws(clean, end)
            em = IDENT_RE.match(clean, tail)
            if em and em.group(0) == "else":
                after_else = _skip_ws(clean, em.end())
                im = IDENT_RE.match(clean, after_else)
                if im and im.group(0) == "if":
                    idx = im.end()
                    cur_kw = "if"
                else:
                    idx = after_else
                    allow_else = False
                    cur_kw = ""
                continue
        return end


def _kw_at(text: str, idx: int, kw: str) -> bool:
    end = idx + len(kw)
    return (
        text[idx:end] == kw
        and (end >= len(text) or not (text[end].isalnum() or text[end] == "_"))
    )


def _is_match_guard_if(clean: str, if_idx: int) -> bool:
    """Return True when `if` at `if_idx` introduces a match-arm guard (reaches `=>` at depth 0)."""
    n = len(clean)
    p = if_idx + 2
    paren = bracket = brace = 0
    while p < n:
        ch = clean[p]
        if ch == "(":
            paren += 1
        elif ch == ")":
            if paren == 0 and bracket == 0 and brace == 0:
                return False
            paren -= 1
        elif ch == "[":
            bracket += 1
        elif ch == "]":
            if paren == 0 and bracket == 0 and brace == 0:
                return False
            bracket -= 1
        elif ch == "{":
            if paren == 0 and bracket == 0 and brace == 0:
                after = _consume_balanced_braces(clean, p)
                after_ws = _skip_ws(clean, after)
                if clean[after_ws:after_ws + 2] == "=>":
                    return True
                if clean[after_ws:after_ws + 2] in ("&&", "||", "==", "!=", "<=", ">="):
                    p = after_ws + 2
                    continue
                if after_ws < n and clean[after_ws] in (".", "?", "+", "-", "*", "/", "%", "<", ">", "&", "|", "^"):
                    p = after_ws + 1
                    continue
                if _kw_at(clean, after_ws, "else"):
                    p = after_ws + 4
                    continue
                if _kw_at(clean, after_ws, "as"):
                    p = after_ws + 2
                    continue
                return False
            brace += 1
        elif ch == "}":
            if paren == 0 and bracket == 0 and brace == 0:
                return False
            brace -= 1
        elif ch == ";" and paren == 0 and bracket == 0 and brace == 0:
            return False
        elif ch == "=" and p + 1 < n and clean[p + 1] == ">" and paren == 0 and bracket == 0 and brace == 0:
            return True
        p += 1
    return False


def _strip_cfg_test_blocks(
    text: str,
    *,
    clean: str | None = None,
    return_clean: bool = False,
) -> str | tuple[str, str]:
    """Blank out test-only `#[cfg(...)]` items/fields/variants using a Rust-aware depth tracker."""
    if "cfg" not in text:
        if return_clean:
            return text, (clean if clean is not None else _strip_rust_non_code(text))
        return text
    if clean is None:
        clean = _strip_rust_non_code(text)
    if not CFG_ATTR_START_RE.search(clean):
        return (text, clean) if return_clean else text
    out = list(text)
    clean_out = list(clean) if return_clean else None
    changed = False
    n = len(clean)
    pos = 0
    control_keywords = {"if", "else", "while", "for", "loop", "match"}
    item_keywords = {"mod", "fn", "impl", "trait", "struct", "enum", "union", "extern", "macro_rules"}
    stmt_keywords = {"const", "static", "let"}
    while True:
        m = CFG_ATTR_START_RE.search(clean, pos)
        if not m:
            break
        parsed = _extract_balanced_parens(clean, m.end() - 1)
        if parsed is None:
            pos = m.end()
            continue
        inner, after_paren = parsed
        after_bracket = _skip_ws(clean, after_paren)
        if after_bracket >= n or clean[after_bracket] != "]":
            pos = after_paren
            continue
        after_bracket += 1
        if not _is_cfg_test_predicate(inner):
            pos = after_bracket
            continue

        start = m.start()
        idx = after_bracket
        # Skip whitespace and any stacked attributes following `#[cfg(...)]`.
        while idx < n:
            idx = _skip_ws(clean, idx)
            if clean[idx:idx + 2] == "#[":
                bdepth = 1
                idx += 2
                while idx < n and bdepth > 0:
                    if clean[idx] == "[":
                        bdepth += 1
                    elif clean[idx] == "]":
                        bdepth -= 1
                    idx += 1
            else:
                break

        # Skip optional visibility and qualifiers to identify the annotated construct.
        scan = _skip_ws(clean, idx)
        while scan < n:
            km = IDENT_RE.match(clean, scan)
            if not km:
                break
            tok = km.group(0)
            after_tok = _skip_ws(clean, km.end())
            if tok == "pub":
                if after_tok < n and clean[after_tok] == "(":
                    vis = _extract_balanced_parens(clean, after_tok)
                    if vis is None:
                        break
                    scan = _skip_ws(clean, vis[1])
                else:
                    scan = after_tok
                continue
            if tok in ("async", "unsafe"):
                nm = IDENT_RE.match(clean, after_tok)
                if nm and nm.group(0) in ("fn", "trait", "impl", "extern", "unsafe", "async", "const", "mod"):
                    scan = after_tok
                    continue
                break
            if tok == "default":
                nm = IDENT_RE.match(clean, after_tok)
                if nm and nm.group(0) in ("fn", "type", "const", "impl", "unsafe", "async"):
                    scan = after_tok
                    continue
                break
            if tok == "const":
                nm = IDENT_RE.match(clean, after_tok)
                if nm and nm.group(0) in ("fn", "unsafe", "extern"):
                    scan = after_tok
                    continue
                break
            if tok == "extern":
                probe = after_tok
                while probe < n and clean[probe].isspace():
                    probe += 1
                nm = IDENT_RE.match(clean, probe)
                if nm and nm.group(0) in ("fn", "unsafe"):
                    scan = probe
                    continue
                break
            break

        # Optional loop/block label: `'label: loop { ... }` or `'label: { ... }`.
        if scan < n and clean[scan] == "'":
            lm = IDENT_RE.match(clean, scan + 1)
            if lm:
                colon = _skip_ws(clean, lm.end())
                if colon < n and clean[colon] == ":":
                    scan = _skip_ws(clean, colon + 1)

        kw_match = IDENT_RE.match(clean, scan)
        kw = kw_match.group(0) if kw_match else ""
        paren = 0
        bracket = 0
        brace = 0
        end = n

        if scan < n and clean[scan] == "{":
            # Standalone block: `#[cfg(test)] { ... }`
            end = _consume_balanced_braces(clean, scan)
        elif kw in control_keywords:
            end = _consume_control_flow_block(clean, scan, kw)
        elif kw in stmt_keywords:
            # `const`, `static`, `let`: consume through top-level `;` (handles brace-initialized consts).
            idx = scan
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
                elif ch == "}":
                    if paren == 0 and bracket == 0 and brace == 0:
                        end = idx
                        break
                    brace = max(0, brace - 1)
                elif ch == ";" and paren == 0 and bracket == 0 and brace == 0:
                    end = idx + 1
                    break
                idx += 1
        elif kw in item_keywords:
            # Block/declaration item: stop after matching `{ ... }` or `;` (tracking `<...>` for const generics).
            angle = 0
            idx = scan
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
                elif ch == "<" and paren == 0 and bracket == 0 and brace == 0:
                    angle += 1
                elif ch == ">" and paren == 0 and bracket == 0 and brace == 0 and angle > 0:
                    if idx == 0 or clean[idx - 1] not in ("-", "="):
                        angle -= 1
                elif ch == "{":
                    if paren == 0 and bracket == 0 and brace == 0 and angle == 0:
                        end = _consume_balanced_braces(clean, idx)
                        break
                    brace += 1
                elif ch == "}":
                    if paren == 0 and bracket == 0 and brace == 0 and angle == 0:
                        end = idx
                        break
                    brace = max(0, brace - 1)
                elif ch == ";" and paren == 0 and bracket == 0 and brace == 0 and angle == 0:
                    end = idx + 1
                    break
                idx += 1
        else:
            # Field, initializer entry, enum variant, match arm, braced macro, param, `use`, `type`, or expr.
            idx = scan
            while idx < n:
                ch = clean[idx]
                if ch == "(":
                    paren += 1
                elif ch == ")":
                    if paren == 0 and bracket == 0 and brace == 0:
                        end = idx
                        break
                    paren = max(0, paren - 1)
                elif ch == "[":
                    bracket += 1
                elif ch == "]":
                    if paren == 0 and bracket == 0 and brace == 0:
                        end = idx
                        break
                    bracket = max(0, bracket - 1)
                elif ch == "{":
                    if paren == 0 and bracket == 0 and brace == 0:
                        is_match_arm = _prev_non_ws_two(clean, idx) == "=>"
                        is_macro_brace = _prev_is_macro_bang(clean, idx)
                        after_brace = _consume_balanced_braces(clean, idx)
                        if is_match_arm or is_macro_brace:
                            tail = _skip_ws(clean, after_brace)
                            if is_macro_brace and tail < n and (
                                clean[tail:tail + 2] in ("=>", "&&", "==", "!=", "<=", ">=")
                                or clean[tail] in ("|", ".", "?", "<", ">", "+", "-", "*", "/", "%", "^", "&")
                                or _kw_at(clean, tail, "as")
                                or _kw_at(clean, tail, "else")
                                or (_kw_at(clean, tail, "if") and _is_match_guard_if(clean, tail))
                            ):
                                idx = after_brace
                                continue
                            if is_match_arm:
                                end = tail + 1 if tail < n and clean[tail] == "," else after_brace
                            else:
                                end = tail + 1 if tail < n and clean[tail] in (",", ";") else after_brace
                            break
                        idx = after_brace
                        continue
                    brace += 1
                elif ch == "}":
                    if paren == 0 and bracket == 0 and brace == 0:
                        end = idx
                        break
                    brace = max(0, brace - 1)
                elif ch == "," and paren == 0 and bracket == 0 and brace == 0:
                    end = idx + 1
                    break
                elif ch == ";" and paren == 0 and bracket == 0 and brace == 0:
                    end = idx + 1
                    break
                idx += 1

        for k in range(start, end):
            if out[k] != "\n":
                out[k] = " "
                if clean_out is not None:
                    clean_out[k] = " "
        changed = True
        pos = end
    if not changed:
        return (text, clean) if return_clean else text
    res = "".join(out)
    if clean_out is not None:
        return res, "".join(clean_out)
    return res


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


def _collect_large_functions(
    repo_root: Path,
    rust_files: list[str],
    *,
    rs_cache: dict[str, tuple[str, str, str, str]] | None = None,
) -> dict[str, int]:
    """Collect non-test Rust functions >= LARGE_FN_LOC_LIMIT lines (disambiguating duplicates stably)."""
    large: dict[str, int] = {}
    for rel in rust_files:
        if _is_test_file(rel):
            continue
        if rs_cache and rel in rs_cache:
            clean = rs_cache[rel][3]
        else:
            raw = _strip_cfg_test_blocks(_read_text(repo_root / rel))
            clean = _strip_rust_non_code(raw)
        n = len(clean)
        found: list[tuple[str, int, int]] = []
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
                found.append((m.group(1), start_line, loc))
        by_name: dict[str, list[tuple[int, int]]] = {}
        for name, start_line, loc in found:
            by_name.setdefault(name, []).append((start_line, loc))
        for name, entries in by_name.items():
            entries.sort(key=lambda item: (-item[1], item[0]))
            if len(entries) == 1:
                large[f"{rel}::{name}"] = entries[0][1]
            else:
                for idx, (_, loc) in enumerate(entries, 1):
                    key = f"{rel}::{name}" if idx == 1 else f"{rel}::{name}#{idx}"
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


def _collect_allow_attrs_by_lint_text(
    text: str,
    counts: dict[str, int],
    *,
    clean: str | None = None,
) -> None:
    if clean is None:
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


def _collect_allow_attrs_by_lint(
    repo_root: Path,
    rust_files: list[str],
    *,
    rs_cache: dict[str, tuple[str, str, str, str]] | None = None,
) -> dict[str, int]:
    """Count `#[allow(...)]`, `#![allow(...)]`, and `#[cfg_attr(..., allow(...))]` per lint name."""
    counts: dict[str, int] = {}
    for rel in rust_files:
        if rs_cache and rel in rs_cache:
            raw, clean_all, _, _ = rs_cache[rel]
            _collect_allow_attrs_by_lint_text(raw, counts, clean=clean_all)
        else:
            _collect_allow_attrs_by_lint_text(_read_text(repo_root / rel), counts)
    return dict(sorted(counts.items()))


def _collect_guc_wiring(
    repo_root: Path,
    rust_files: list[str],
    *,
    rs_cache: dict[str, tuple[str, str, str, str]] | None = None,
) -> dict[str, int]:
    """Report wired vs unwired `GUC_DEFS` entries (exact quoted literal in non-test Rust)."""
    table_path = repo_root / "crates/pgarbor/src/guc_table.rs"
    if not table_path.is_file():
        return {"total": 0, "wired": 0, "unwired": 0}
    table_text = rs_cache["crates/pgarbor/src/guc_table.rs"][0] if rs_cache and "crates/pgarbor/src/guc_table.rs" in rs_cache else _read_text(table_path)
    guc_names = re.findall(r'name:\s*"([^"]+)"', table_text)
    skip_files = {"crates/pgarbor/src/guc_table.rs", "crates/pgarbor-types/src/guc_flags.rs"}
    quoted_lower: set[str] = set()
    quoted_re = re.compile(r'"([A-Za-z_][A-Za-z0-9_]*)"')
    for rel in rust_files:
        if rel in skip_files or _is_test_file(rel):
            continue
        text = rs_cache[rel][2] if rs_cache and rel in rs_cache else _strip_cfg_test_blocks(_read_text(repo_root / rel))
        for tok in quoted_re.findall(text):
            quoted_lower.add(tok.lower())
    wired = sum(1 for name in guc_names if name.lower() in quoted_lower)
    return {"total": len(guc_names), "wired": wired, "unwired": len(guc_names) - wired}


def _collect_unchecked_abs(
    repo_root: Path,
    rust_files: list[str],
    *,
    rs_cache: dict[str, tuple[str, str, str, str]] | None = None,
) -> list[str]:
    """Collect non-test `.abs()` calls that are not clearly floating-point math.

    Float math (e.g., `f32`/`f64`/decimal literals on the line, trig/sqrt calls,
    or test assertions) is excluded; remaining integer/unchecked `.abs()` calls are returned as
    `path:line` entries and ratcheted.
    """
    hits: list[str] = []
    float_hint_re = re.compile(r'(\d+\.\d+|\be-\d+|f32|f64|float|sqrt|sin|cos|recall|penalty|diff_f|eps|tol)', re.I)
    for rel in rust_files:
        if _is_test_file(rel):
            continue
        if rs_cache and rel in rs_cache:
            raw, clean = rs_cache[rel][2], rs_cache[rel][3]
        else:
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
    unsafe_count = 0
    unimplemented_count = 0
    # Cache (raw, clean_all, stripped_cfg, clean_stripped) once per .rs file.
    rs_cache: dict[str, tuple[str, str, str, str]] = {}

    for rel in rust_files:
        text = _read_text(repo_root / rel)
        clean_all = _strip_rust_non_code(text)
        stripped_cfg, clean_stripped = _strip_cfg_test_blocks(text, clean=clean_all, return_clean=True)
        rs_cache[rel] = (text, clean_all, stripped_cfg, clean_stripped)

        loc = text.count("\n") + (1 if text and not text.endswith("\n") else 0)
        if loc > NEW_FILE_LOC_LIMIT:
            large_files[rel] = loc

        for raw in text.splitlines():
            code = _strip_rust_line_comment(raw)
            unsafe_count += len(UNSAFE_SITE_RE.findall(code))
            unimplemented_count += len(UNIMPL_SITE_RE.findall(code))

    parser_rel = "crates/pgarbor-sql/src/parser.rs"
    parser_text = rs_cache[parser_rel][0] if parser_rel in rs_cache else ""
    parser_loc = parser_text.count("\n") + (1 if parser_text and not parser_text.endswith("\n") else 0)
    parser_nul_markers = sum(
        len(PARSER_NUL_RE.findall(_strip_rust_comments_keep_strings(rs_cache[rel][2])))
        for rel in rust_files
        if rel.startswith("crates/pgarbor-sql/src/parser") and rel.endswith(".rs") and not _is_test_file(rel)
    )

    large_functions = _collect_large_functions(repo_root, rust_files, rs_cache=rs_cache)
    allow_attrs_by_lint = _collect_allow_attrs_by_lint(repo_root, rust_files, rs_cache=rs_cache)
    allow_count = sum(allow_attrs_by_lint.values())
    guc_wiring = _collect_guc_wiring(repo_root, rust_files, rs_cache=rs_cache)
    unchecked_abs = _collect_unchecked_abs(repo_root, rust_files, rs_cache=rs_cache)
    contrib_overlap = _check_contrib_controls_overlap(repo_root)
    versions = _check_packaging_versions(repo_root)
    ffi_sync = _check_ffi_header_sync(repo_root)
    escaping_includes = _check_escaping_includes(repo_root, rust_files, rs_cache=rs_cache)
    claude_links = _check_claude_session_links(repo_root, all_files, rs_cache=rs_cache)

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
    assert stripped_rs.count("{") == stripped_rs.count("}"), stripped_rs

    # Field-level #[cfg(test)] stops at enclosing top-level `,` and preserves following prod fields & brace balance.
    field_rs = (
        "struct SpillRun {\n"
        "    file_id: u64,\n"
        "    #[cfg(test)]\n"
        "    rows: u64,\n"
        "    bytes: u64,\n"
        "    #[cfg(test)]\n"
        "    extra: usize\n"
        "}\n"
        "impl SpillRun {\n"
        "    fn init(file_id: u64, bytes: u64) -> Self {\n"
        "        Self {\n"
        "            file_id,\n"
        "            #[cfg(test)]\n"
        "            rows: 0,\n"
        "            bytes,\n"
        "        }\n"
        "    }\n"
        "}\n"
        "#[cfg(test)]\n"
        "const TEST_CFG: SpillRun = SpillRun { file_id: 1, bytes: 2 };\n"
        "pub fn after_const() -> u32 { 42 }\n"
    )
    stripped_field = _strip_cfg_test_blocks(field_rs)
    assert "rows: u64" not in stripped_field
    assert "extra: usize" not in stripped_field
    assert "rows: 0" not in stripped_field
    assert "TEST_CFG" not in stripped_field
    assert "bytes: u64," in stripped_field
    assert "bytes," in stripped_field
    assert "pub fn after_const()" in stripped_field
    assert stripped_field.count("{") == stripped_field.count("}"), stripped_field

    # Nested block comments and \x / \u escapes in Rust lexer.
    lex_rs = (
        "/* outer /* inner */ still comment */ let a = 1;\n"
        "let c1 = '\\x7f';\n"
        "let c2 = '\\u{1f600}';\n"
        "let s = \"/* not a comment */\";\n"
        "fn lifetime<'a, 'b>(x: &'a str, y: &'b str) -> &'a str { x }\n"
    )
    lex_clean = _strip_rust_non_code(lex_rs)
    assert "inner" not in lex_clean and "still comment" not in lex_clean
    assert "let a = 1;" in lex_clean
    assert "\\x7f" not in lex_clean and "\\u{1f600}" not in lex_clean
    assert "not a comment" not in lex_clean
    assert "fn lifetime<'a, 'b>(x: &'a str, y: &'b str) -> &'a str { x }" in lex_clean

    # cfg(all(test, ...)) is stripped; cfg(any(test, feature = "prod")) and cfg(not(test)) are preserved.
    cfg_pred_rs = (
        "#[cfg(all(test, unix))]\n"
        "fn unix_test_only() { let _ = 1; }\n"
        "#[cfg(any(test, feature = \"prod\"))]\n"
        "fn shared_with_prod() { let _ = 2; }\n"
        "#[cfg(not(test))]\n"
        "fn prod_only() { let _ = 3; }\n"
    )
    cfg_pred_clean = _strip_cfg_test_blocks(cfg_pred_rs)
    assert "unix_test_only" not in cfg_pred_clean
    assert "shared_with_prod" in cfg_pred_clean
    assert "prod_only" in cfg_pred_clean

    # Section-bounded TOML helper ignores keys in other sections.
    toml_sample = (
        "[other]\nversion = \"9.9.9\"\n"
        "[workspace.package]\nname = \"pgarbor\"\nversion = \"0.1.0\"\n"
        "[workspace.dependencies]\nversion = \"8.8.8\"\n"
    )
    assert _extract_toml_section_value(toml_sample, "workspace.package", "version") == "0.1.0"
    assert _extract_toml_section_value(toml_sample, "project", "version") is None

    # Test-file helper skips *_tests.rs consistently.
    assert _is_test_file("crates/x/src/foo_tests.rs")
    assert _is_test_file("crates/x/src/foo_test.rs")
    assert _is_test_file("crates/x/tests/it.rs")
    assert not _is_test_file("crates/x/src/foo.rs")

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

    # Control-flow #[cfg(test)] blocks (including else-if chains, loops, match) preserve following prod statements.
    cf_rs = (
        "fn probe(cond: bool, opt: Option<i32>) -> i32 {\n"
        "    #[cfg(test)]\n"
        "    if let Some(plan) = opt {\n"
        "        return plan;\n"
        "    }\n"
        "    fill_prod();\n"
        "    #[cfg(test)]\n"
        "    if cond {\n"
        "        test_a();\n"
        "    } else if !cond {\n"
        "        test_b();\n"
        "    } else {\n"
        "        test_c();\n"
        "    }\n"
        "    keep_after_if_chain();\n"
        "    #[cfg(test)]\n"
        "    while cond { test_while(); }\n"
        "    keep_after_while();\n"
        "    #[cfg(test)]\n"
        "    for _x in 0..1 { test_for(); }\n"
        "    keep_after_for();\n"
        "    #[cfg(test)]\n"
        "    'lbl: loop { test_loop(); break 'lbl; }\n"
        "    keep_after_loop();\n"
        "    #[cfg(test)]\n"
        "    match opt { Some(_) => test_m1(), None => test_m2() }\n"
        "    keep_after_match();\n"
        "    1\n"
        "}\n"
    )
    cf_stripped = _strip_cfg_test_blocks(cf_rs)
    for gone in ("return plan", "test_a()", "test_b()", "test_c()", "test_while()", "test_for()", "test_loop()", "test_m1()", "test_m2()"):
        assert gone not in cf_stripped, f"{gone!r} should be stripped"
    for kept in ("fill_prod()", "keep_after_if_chain()", "keep_after_while()", "keep_after_for()", "keep_after_loop()", "keep_after_match()"):
        assert kept in cf_stripped, f"{kept!r} should be preserved"
    assert cf_stripped.count("{") == cf_stripped.count("}"), cf_stripped

    # Braced macro invocation #[cfg(test)] foo! { ... } preserves following statement.
    macro_rs = (
        "fn run() {\n"
        "    #[cfg(test)]\n"
        "    helper::trace! { let _ = 1; }\n"
        "    after_macro_no_semi();\n"
        "    #[cfg(test)]\n"
        "    other_macro! { let _ = 2; };\n"
        "    after_macro_semi();\n"
        "    match v {\n"
        "        #[cfg(test)]\n"
        "        pat_mac! { x } => { test_pat_arm(x); },\n"
        "        #[cfg(test)]\n"
        "        other_pat! { a } | Alt => { test_or_arm(); },\n"
        "        #[cfg(test)]\n"
        "        pat_mac! { x } if x > 0 => { test_guard_arm(x); },\n"
        "        #[cfg(test)]\n"
        "        _ if mac! { true } && c => { test_guard_expr(); },\n"
        "        _ => prod_arm(),\n"
        "    }\n"
        "    #[cfg(test)]\n"
        "    vec_mac! { 1 }.len();\n"
        "    after_method_macro();\n"
        "}\n"
    )
    macro_stripped = _strip_cfg_test_blocks(macro_rs)
    assert "let _ = 1" not in macro_stripped
    assert "let _ = 2" not in macro_stripped
    assert "test_pat_arm" not in macro_stripped
    assert "test_or_arm" not in macro_stripped
    assert "test_guard_arm" not in macro_stripped
    assert "test_guard_expr" not in macro_stripped
    assert "vec_mac" not in macro_stripped
    assert "after_macro_no_semi();" in macro_stripped
    assert "after_macro_semi();" in macro_stripped
    assert "after_method_macro();" in macro_stripped
    assert "prod_arm()" in macro_stripped
    assert macro_stripped.count("{") == macro_stripped.count("}"), macro_stripped

    # Wave 49: statement-position `if` after braced macro must not be swallowed,
    # while match-arm guards (including struct literals) and comparison/arith/`as` continuations are stripped.
    macro_cont_rs = (
        "fn run(cond: bool, v: i32) {\n"
        "    #[cfg(test)]\n"
        "    helper! { let _ = 1; }\n"
        "    if cond { prod_if_after_macro(); }\n"
        "    #[cfg(test)]\n"
        "    helper2! { 1 }\n"
        "    assert_prod();\n"
        "    match v {\n"
        "        #[cfg(test)]\n"
        "        pat_s! { x } if x == Foo { a: 1 } => { test_struct_guard(); },\n"
        "        _ => prod_match_arm(),\n"
        "    }\n"
        "    #[cfg(test)] calc_eq! { 1 } == 1;\n"
        "    #[cfg(test)] calc_ne! { 1 } != 2;\n"
        "    #[cfg(test)] calc_lt! { 1 } < 2;\n"
        "    #[cfg(test)] calc_le! { 1 } <= 2;\n"
        "    #[cfg(test)] calc_gt! { 1 } > 0;\n"
        "    #[cfg(test)] calc_ge! { 1 } >= 0;\n"
        "    #[cfg(test)] calc_add! { 1 } + 2;\n"
        "    #[cfg(test)] calc_sub! { 1 } - 2;\n"
        "    #[cfg(test)] calc_mul! { 1 } * 2;\n"
        "    #[cfg(test)] calc_div! { 1 } / 2;\n"
        "    #[cfg(test)] calc_as! { 1 } as usize;\n"
        "    #[cfg(test)] calc_mod! { 5 } % 2;\n"
        "    #[cfg(test)] calc_xor! { 5 } ^ 2;\n"
        "    #[cfg(test)] calc_and! { 5 } & 2;\n"
        "    #[cfg(test)] mac_else! { 1 } else { 2 };\n"
        "    match v {\n"
        "        #[cfg(test)]\n"
        "        pat_e! { x } if if cond { mac_a! { x } } else { mac_b! { x } } % 2 == 0 => { test_else_guard(); },\n"
        "        #[cfg(test)]\n"
        "        pat_b! { x } if mac_c! { x } ^ 1 & 3 != 0 => { test_bit_guard(); },\n"
        "        #[cfg(test)]\n"
        "        pat_as! { x } if mac_as! { x } as usize == 1 => { test_as_guard(); },\n"
        "        _ => prod_after_w50_match(),\n"
        "    }\n"
        "    after_all_conts();\n"
        "}\n"
    )
    mc_stripped = _strip_cfg_test_blocks(macro_cont_rs)
    for gone in (
        "let _ = 1", "test_struct_guard", "calc_eq", "calc_ne", "calc_lt", "calc_le",
        "calc_gt", "calc_ge", "calc_add", "calc_sub", "calc_mul", "calc_div", "calc_as",
        "calc_mod", "calc_xor", "calc_and", "mac_else", "test_else_guard", "test_bit_guard",
        "mac_a", "mac_b", "mac_c", "mac_as", "test_as_guard",
    ):
        assert gone not in mc_stripped, f"{gone!r} should be stripped"
    for kept in ("prod_if_after_macro()", "assert_prod()", "prod_match_arm()", "prod_after_w50_match()", "after_all_conts()"):
        assert kept in mc_stripped, f"{kept!r} should be preserved"
    assert mc_stripped.count("{") == mc_stripped.count("}"), mc_stripped

    # Struct patterns inside `if let`, `else if let`, let-chains, `while let`, and `for`.
    struct_pat_rs = (
        "fn patterns(val: Foo, next: impl FnMut() -> Option<Foo>, items: Vec<Foo>) {\n"
        "    #[cfg(test)]\n"
        "    if let Foo { x } = val {\n"
        "        test_if_let(x);\n"
        "    } else if let Bar { y } = val {\n"
        "        test_else_if_let(y);\n"
        "    } else {\n"
        "        test_else();\n"
        "    }\n"
        "    keep_after_if_let();\n"
        "    #[cfg(test)]\n"
        "    if let Foo { x } = val && let Bar { y } = val {\n"
        "        test_let_chain(x, y);\n"
        "    }\n"
        "    keep_after_let_chain();\n"
        "    #[cfg(test)]\n"
        "    while let Foo { x } = next() {\n"
        "        test_while_let(x);\n"
        "    }\n"
        "    keep_after_while_let();\n"
        "    #[cfg(test)]\n"
        "    for Foo { x } in items {\n"
        "        test_for_pat(x);\n"
        "    }\n"
        "    keep_after_for_pat();\n"
        "}\n"
    )
    sp_stripped = _strip_cfg_test_blocks(struct_pat_rs)
    for gone in ("test_if_let", "test_else_if_let", "test_else", "test_let_chain", "test_while_let", "test_for_pat"):
        assert gone not in sp_stripped, f"{gone!r} should be stripped"
    for kept in ("keep_after_if_let()", "keep_after_let_chain()", "keep_after_while_let()", "keep_after_for_pat()"):
        assert kept in sp_stripped, f"{kept!r} should be preserved"
    assert sp_stripped.count("{") == sp_stripped.count("}"), sp_stripped

    # Const-generic `<{ ... }>` blocks in item signatures must not terminate stripping early.
    const_gen_rs = (
        "#[cfg(test)]\n"
        "fn f<T: Trait<Item = fn() -> i32>>() -> Foo<{ 1 }> {\n"
        "    test_body()\n"
        "}\n"
        "pub fn prod_after_const_generic() -> i32 { 7 }\n"
    )
    cg_stripped, cg_clean = _strip_cfg_test_blocks(const_gen_rs, return_clean=True)
    assert "test_body()" not in cg_stripped
    assert "Foo<{ 1 }>" not in cg_stripped
    assert "pub fn prod_after_const_generic()" in cg_stripped
    assert cg_clean == _strip_rust_non_code(cg_stripped)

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
