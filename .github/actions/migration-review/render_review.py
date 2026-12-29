#!/usr/bin/env python3
"""Render PGArbor migrate check, diff-sql, and plan-diff outputs as a Markdown PR review."""
from __future__ import annotations

import argparse
import json
import sys
import tempfile
from pathlib import Path
from typing import Any

COMMENT_MARKER = "<!-- pgarbor-migration-review -->"


def _escape_cell(value: Any) -> str:
    text = str(value) if value is not None else "—"
    return text.replace("\\", "\\\\").replace("|", "\\|").replace("\r", " ").replace("\n", "<br>")


def _code_fence(text: str, lang: str = "sql") -> str:
    max_ticks = 0
    current = 0
    for ch in text:
        if ch == "`":
            current += 1
            if current > max_ticks:
                max_ticks = current
        else:
            current = 0
    fence = "`" * max(3, max_ticks + 1)
    body = text.rstrip("\n")
    return f"{fence}{lang}\n{body}\n{fence}"


def _format_count(value: Any) -> str:
    if value is None:
        return "—"
    if isinstance(value, bool):
        return str(value)
    if isinstance(value, int):
        return f"{value:,}"
    return _escape_cell(value)


def _format_delta(value: Any) -> str:
    if value is None:
        return "—"
    if isinstance(value, int):
        if value > 0:
            return f"+{value:,}"
        return f"{value:,}"
    return _escape_cell(value)


def _format_ratio(value: Any) -> str:
    if isinstance(value, (int, float)):
        return f"{value:.2f}x"
    return "—"


def load_diff_sql(path: Path | None) -> tuple[str, list[str]]:
    if path is None:
        return "", []
    raw = path.read_text(encoding="utf-8")
    stripped = raw.strip()
    if not stripped:
        return "", []
    if stripped.startswith("{"):
        try:
            payload = json.loads(stripped)
        except json.JSONDecodeError:
            payload = None
        if isinstance(payload, dict) and ("sql" in payload or "statements" in payload):
            stmts = payload.get("statements") or []
            sql = str(payload.get("sql") or "")
            if not sql and stmts:
                sql = "\n".join(str(s) for s in stmts)
            if not isinstance(stmts, list):
                stmts = []
            return sql.strip(), [str(s) for s in stmts]
    return stripped, [stmt.strip() for stmt in stripped.split(";") if stmt.strip()]


def render_review(
    migrate: dict[str, Any],
    *,
    diff_sql: str = "",
    diff_statements: list[str] | None = None,
    plan_diff: dict[str, Any] | None = None,
    title: str = "PGArbor Migration Review",
) -> str:
    sql_ok = bool(migrate.get("sql_ok", False))
    migrate_ok = bool(migrate.get("ok", False))
    strict = bool(migrate.get("strict", False))
    source_branch = str(migrate.get("source_branch") or "unknown")
    hazards = migrate.get("hazards") or []
    high_hazards = int(migrate.get("high_hazards") or 0)
    medium_hazards = int(migrate.get("medium_hazards") or 0)
    schema_changes = migrate.get("schema") or []
    row_deltas = migrate.get("row_deltas") or []
    error = migrate.get("error")
    failed_idx = migrate.get("failed_statement_index")
    failed_stmt = migrate.get("failed_statement")

    plan_entries = (plan_diff or {}).get("entries") or []
    plan_regressions = [e for e in plan_entries if e.get("regressed")]
    plan_has_error = any(e.get("error_a") or e.get("error_b") for e in plan_entries)
    passed = migrate_ok and sql_ok and not plan_regressions

    badge_url = (
        "https://img.shields.io/badge/PGArbor_Migration-PASS-2ea44f"
        if passed
        else "https://img.shields.io/badge/PGArbor_Migration-FAIL-cb2431"
    )
    badge_label = "PASS" if passed else "FAIL"

    lines: list[str] = [
        COMMENT_MARKER,
        f"## {title}",
        "",
        f"![{badge_label}]({badge_url}) **Status:** `{badge_label}`",
        "",
        "| Check | Value |",
        "| --- | --- |",
        f"| Source branch | `{_escape_cell(source_branch)}` |",
        f"| SQL execution | `{'ok' if sql_ok else 'failed'}` |",
        f"| Strict mode | `{'on' if strict else 'off'}` |",
        f"| Hazards | `{high_hazards}` high, `{medium_hazards}` medium ({len(hazards)} total) |",
        f"| Schema changes | `{len(schema_changes)}` |",
        f"| Row-count deltas | `{len(row_deltas)}` |",
    ]
    if plan_diff is not None:
        lines.append(
            f"| Plan diffs | `{len(plan_entries)}` checked, `{len(plan_regressions)}` regressed"
            + (" (with errors)" if plan_has_error else "")
            + " |"
        )

    if error:
        lines.extend(["", "### Execution Error", ""])
        sqlstate = error.get("sqlstate", "ERROR")
        message = error.get("message", "")
        if failed_idx is not None:
            lines.append(f"- **Statement index:** `{failed_idx}`")
        lines.append(f"- **SQLSTATE:** `{_escape_cell(sqlstate)}`")
        lines.append(f"- **Message:** {_escape_cell(message)}")
        if error.get("detail"):
            lines.append(f"- **Detail:** {_escape_cell(error['detail'])}")
        if error.get("hint"):
            lines.append(f"- **Hint:** {_escape_cell(error['hint'])}")
        if failed_stmt:
            lines.extend(["", _code_fence(str(failed_stmt), "sql")])

    lines.extend(["", "### Hazards", ""])
    if hazards:
        lines.extend([
            "| severity | rule | line | message |",
            "| --- | --- | --- | --- |",
        ])
        for h in hazards:
            sev = _escape_cell(h.get("severity", "unknown"))
            rule = f"`{_escape_cell(h.get('rule', ''))}`"
            line_no = _escape_cell(h.get("line", ""))
            msg = _escape_cell(h.get("message", ""))
            lines.append(f"| **{sev}** | {rule} | {line_no} | {msg} |")
    else:
        lines.append("No migration hazards detected.")

    lines.extend(["", "### Table Row-Count Deltas", ""])
    if row_deltas:
        lines.extend([
            "| table | before | after | delta |",
            "| --- | ---: | ---: | ---: |",
        ])
        for row in row_deltas:
            tbl = f"`{_escape_cell(row.get('table', ''))}`"
            before = _format_count(row.get("before"))
            after = _format_count(row.get("after"))
            delta = _format_delta(row.get("delta"))
            lines.append(f"| {tbl} | {before} | {after} | {delta} |")
    else:
        lines.append("No table row-count changes observed.")

    if schema_changes:
        lines.extend(["", "### Schema Changes", ""])
        for change in schema_changes:
            kind = str(change.get("kind", "")).lower()
            sigil = {"added": "+", "removed": "-", "modified": "~"}.get(kind, "*")
            obj_type = change.get("object_type", "object")
            name = change.get("name", "")
            details = change.get("details") or []
            suffix = f": {'; '.join(str(d) for d in details)}" if details else ""
            lines.append(f"- `{sigil} {obj_type} {name}{suffix}`")

    if plan_diff is not None:
        lines.extend(["", "### Plan Diff", ""])
        branch_a = _escape_cell(plan_diff.get("branch_a", "base"))
        branch_b = _escape_cell(plan_diff.get("branch_b", "candidate"))
        mode = "EXPLAIN ANALYZE" if plan_diff.get("analyze") else "EXPLAIN"
        lines.append(f"Compared `{branch_a}` -> `{branch_b}` ({mode}).")
        lines.append("")
        if plan_entries:
            lines.extend([
                "| status | statement | cost ratio | time ratio | flags |",
                "| --- | --- | ---: | ---: | --- |",
            ])
            for entry in plan_entries:
                if entry.get("error_a") or entry.get("error_b"):
                    status = "error"
                elif entry.get("regressed"):
                    status = "**regression**"
                elif entry.get("shape_changed"):
                    status = "shape changed"
                else:
                    status = "ok"
                stmt = str(entry.get("statement", "")).strip()
                if len(stmt) > 80:
                    stmt = stmt[:77] + "..."
                flags = entry.get("flags") or []
                if entry.get("error_a"):
                    flags = [*flags, f"err_a: {entry['error_a']}"]
                if entry.get("error_b"):
                    flags = [*flags, f"err_b: {entry['error_b']}"]
                flag_text = _escape_cell(", ".join(str(f) for f in flags) if flags else "—")
                lines.append(
                    f"| {status} | `{_escape_cell(stmt)}` | "
                    f"{_format_ratio(entry.get('cost_ratio'))} | "
                    f"{_format_ratio(entry.get('time_ratio'))} | {flag_text} |"
                )
        else:
            lines.append("No plan diff entries reported.")

    ddl_text = diff_sql.strip()
    stmt_count = len(diff_statements) if diff_statements is not None else (
        len([s for s in ddl_text.split(";") if s.strip()]) if ddl_text else 0
    )
    lines.extend(["", f"<details><summary>DDL preview ({stmt_count} statements)</summary>", ""])
    if ddl_text:
        lines.append(_code_fence(ddl_text, "sql"))
    else:
        lines.append("_No DDL changes generated._")
    lines.extend(["", "</details>", ""])

    return "\n".join(lines)


def _self_test() -> None:
    clean_migrate = {
        "source_branch": "main",
        "scratch_branch": "__pgarbor_migrate_check_1",
        "scratch_deleted": True,
        "sql_ok": True,
        "strict": True,
        "failed_statement_index": None,
        "failed_statement": None,
        "error": None,
        "hazards": [],
        "high_hazards": 0,
        "medium_hazards": 0,
        "base_seq": 1,
        "head_seq": 2,
        "schema": [
            {"kind": "Added", "object_type": "table", "name": "public.events", "details": []},
        ],
        "row_deltas": [
            {"table": "public.events", "before": None, "after": 0, "delta": None},
        ],
        "ok": True,
    }
    md_pass = render_review(clean_migrate, diff_sql="CREATE TABLE public.events (id bigint);", diff_statements=["CREATE TABLE public.events (id bigint);"])
    assert COMMENT_MARKER in md_pass
    assert "**Status:** `PASS`" in md_pass
    assert "No migration hazards detected." in md_pass
    assert "`public.events`" in md_pass
    assert "<details><summary>DDL preview (1 statements)</summary>" in md_pass
    assert "CREATE TABLE public.events" in md_pass

    failing_migrate = {
        "source_branch": "main",
        "scratch_branch": "__pgarbor_migrate_check_2",
        "scratch_deleted": True,
        "sql_ok": False,
        "strict": True,
        "failed_statement_index": 1,
        "failed_statement": "ALTER TABLE users DROP COLUMN email;",
        "error": {
            "sqlstate": "42703",
            "message": "column | \"email\" does not exist\nline2",
            "detail": "missing column",
            "hint": "check schema",
            "position": 10,
        },
        "hazards": [
            {
                "severity": "high",
                "rule": "drop-column",
                "line": 3,
                "message": "Dropping column email | breaks readers",
                "statement": "ALTER TABLE users DROP COLUMN email;",
            },
            {
                "severity": "medium",
                "rule": "add-index-blocking",
                "line": 5,
                "message": "CREATE INDEX without CONCURRENTLY",
                "statement": "CREATE INDEX idx_u ON users (id);",
            },
        ],
        "high_hazards": 1,
        "medium_hazards": 1,
        "base_seq": 2,
        "head_seq": 2,
        "schema": [],
        "row_deltas": [
            {"table": "public.users", "before": 1000, "after": 1005, "delta": 5},
            {"table": "public.audit", "before": 10, "after": 0, "delta": -10},
        ],
        "ok": False,
    }
    plan_diff = {
        "branch_a": "main",
        "branch_b": "feature/idx",
        "analyze": True,
        "any_shape_change": True,
        "any_regression": True,
        "entries": [
            {
                "statement": "SELECT * FROM users WHERE email = 'a@b.c'",
                "shape_changed": True,
                "cost_ratio": 4.25,
                "time_ratio": 2.5,
                "regressed": True,
                "flags": ["seq_scan_introduced"],
                "error_a": None,
                "error_b": None,
            },
            {
                "statement": "SELECT 1",
                "shape_changed": False,
                "cost_ratio": 1.0,
                "time_ratio": 1.0,
                "regressed": False,
                "flags": [],
                "error_a": None,
                "error_b": None,
            },
        ],
    }
    md_fail = render_review(
        failing_migrate,
        diff_sql="SELECT '```embedded```';",
        plan_diff=plan_diff,
    )
    assert "**Status:** `FAIL`" in md_fail
    assert "| severity | rule | line | message |" in md_fail
    assert "`drop-column`" in md_fail
    assert "breaks readers" in md_fail
    assert "\\|" in md_fail
    assert "+5" in md_fail
    assert "-10" in md_fail
    assert "**regression**" in md_fail
    assert "4.25x" in md_fail
    assert "2.50x" in md_fail
    assert "seq_scan_introduced" in md_fail
    assert "````sql" in md_fail

    with tempfile.TemporaryDirectory() as tmp:
        json_path = Path(tmp) / "diff.json"
        json_path.write_text(
            json.dumps({
                "branch": "feature",
                "sql": "ALTER TABLE t ADD COLUMN x int;\n",
                "statements": ["ALTER TABLE t ADD COLUMN x int;"],
            }),
            encoding="utf-8",
        )
        sql, stmts = load_diff_sql(json_path)
        assert sql == "ALTER TABLE t ADD COLUMN x int;"
        assert stmts == ["ALTER TABLE t ADD COLUMN x int;"]

        raw_path = Path(tmp) / "diff.sql"
        raw_path.write_text("CREATE TABLE a (id int); CREATE TABLE b (id int);", encoding="utf-8")
        sql2, stmts2 = load_diff_sql(raw_path)
        assert len(stmts2) == 2
        assert "CREATE TABLE a" in sql2

    print("render_review.py self-test PASSED")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--migrate-json", type=Path, help="Path to `pgarbor migrate check --json` output")
    parser.add_argument("--diff-sql", type=Path, help="Path to `pgarbor diff-sql --json` or raw `.sql` output")
    parser.add_argument("--plan-diff-json", type=Path, help="Path to `pgarbor plan-diff --json` output")
    parser.add_argument("--title", default="PGArbor Migration Review", help="Heading for the rendered review")
    parser.add_argument("--output", type=Path, help="Write Markdown to this path instead of stdout")
    parser.add_argument("--fail-on-hazard", action="store_true", help="Exit 1 when the review status is FAIL")
    parser.add_argument("--self-test", action="store_true", help="Run built-in unit tests and exit")
    args = parser.parse_args()

    if args.self_test:
        _self_test()
        return 0

    if not args.migrate_json:
        parser.error("--migrate-json is required unless --self-test is specified")

    migrate = json.loads(args.migrate_json.read_text(encoding="utf-8"))
    diff_sql, diff_stmts = load_diff_sql(args.diff_sql)
    plan_diff = None
    if args.plan_diff_json is not None:
        plan_diff = json.loads(args.plan_diff_json.read_text(encoding="utf-8"))

    rendered = render_review(
        migrate,
        diff_sql=diff_sql,
        diff_statements=diff_stmts,
        plan_diff=plan_diff,
        title=args.title,
    )

    if args.output is not None:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(rendered, encoding="utf-8")
    else:
        sys.stdout.write(rendered)

    if args.fail_on_hazard:
        plan_entries = (plan_diff or {}).get("entries") or []
        plan_regressed = any(e.get("regressed") for e in plan_entries)
        if not (migrate.get("ok") and migrate.get("sql_ok") and not plan_regressed):
            return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
