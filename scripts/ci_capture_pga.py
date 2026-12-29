#!/usr/bin/env python3
"""CI failure time-capsule helper: bundle a `.pga` database (or exported branch) with diagnostics."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

CI_ENV_KEYS = (
    "GITHUB_REPOSITORY",
    "GITHUB_RUN_ID",
    "GITHUB_RUN_ATTEMPT",
    "GITHUB_SHA",
    "GITHUB_REF_NAME",
    "GITHUB_WORKFLOW",
    "GITHUB_JOB",
)


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def _detect_pgarbor_version(pgarbor_bin: str) -> str | None:
    try:
        proc = subprocess.run(
            [pgarbor_bin, "version", "--json"],
            check=False,
            capture_output=True,
            text=True,
            timeout=10,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    if proc.returncode != 0:
        return None
    try:
        payload = json.loads(proc.stdout)
    except json.JSONDecodeError:
        return None
    ver = payload.get("version")
    return str(ver) if ver is not None else None


def _collect_ci_metadata() -> dict[str, str]:
    meta: dict[str, str] = {}
    for key in CI_ENV_KEYS:
        val = os.environ.get(key)
        if val:
            meta[key.lower()] = val
    return meta


def _safe_bundle_filename(source_db: Path, export_branch: str | None) -> str:
    base = source_db.name
    if not base or base in (".", ".."):
        raise ValueError(f"Invalid database filename: {source_db}")
    if export_branch:
        stem = source_db.stem or "database"
        safe_branch = "".join(ch if ch.isalnum() or ch in ("-", "_", ".") else "-" for ch in export_branch).strip("-.")
        if not safe_branch:
            safe_branch = "branch"
        return f"{stem}-{safe_branch}.pga"
    return base


def _render_readme(manifest: dict[str, Any]) -> str:
    bundle_file = manifest["bundle_file"]
    quoted_file = shlex.quote(bundle_file)
    branch_hint = manifest.get("branch")
    shell_cmd = f"pgarbor shell {quoted_file}"
    if manifest["mode"] == "copy" and branch_hint:
        shell_cmd += f" --branch {shlex.quote(branch_hint)}"

    lines = [
        "# PGArbor CI Failure Time-Capsule",
        "",
        "This artifact captures the database state recorded when a CI step failed.",
        "",
        "## Bundle metadata",
        "",
        "| Field | Value |",
        "| --- | --- |",
        f"| File | `{bundle_file}` |",
        f"| Mode | `{manifest['mode']}` |",
        f"| Branch | `{branch_hint or '(default)'}` |",
        f"| Exit status | `{manifest['exit_status']}` |",
        f"| Captured at (UTC) | `{manifest['captured_at']}` |",
        f"| Size (bytes) | `{manifest['size_bytes']:,}` |",
        f"| SHA-256 | `{manifest['sha256']}` |",
    ]
    if manifest.get("pgarbor_version"):
        lines.append(f"| PGArbor version | `{manifest['pgarbor_version']}` |")
    if manifest.get("note"):
        lines.append(f"| Note | {manifest['note']} |")

    ci = manifest.get("ci") or {}
    if ci:
        lines.extend(["", "## CI context", ""])
        for key, val in sorted(ci.items()):
            lines.append(f"- **{key}:** `{val}`")

    lines.extend([
        "",
        "## Local debugging commands",
        "",
        "Verify the bundle checksum first:",
        "",
        "```sh",
        f"sha256sum {quoted_file}  # or: shasum -a 256 {quoted_file}",
        f"# expected: {manifest['sha256']}",
        "```",
        "",
        "Inspect and query the captured database locally:",
        "",
        "```sh",
        f"pgarbor status {quoted_file}",
        f"pgarbor doctor {quoted_file}",
        f"pgarbor verify {quoted_file}",
        shell_cmd,
        "```",
        "",
        "See `manifest.json` for machine-readable metadata.",
        "",
    ])
    return "\n".join(lines)


def _atomic_write_text(dest: Path, content: str) -> None:
    tmp = dest.with_name(f".{dest.name}.tmp.{os.getpid()}")
    try:
        tmp.write_text(content, encoding="utf-8")
        os.replace(tmp, dest)
    except BaseException:
        tmp.unlink(missing_ok=True)
        raise


def capture_bundle(
    *,
    db_path: Path,
    out_dir: Path,
    branch: str | None = None,
    export_branch: str | None = None,
    target_name: str = "main",
    include_snapshots: bool = False,
    pgarbor_bin: str = "pgarbor",
    exit_status: int = 1,
    note: str | None = None,
    overwrite: bool = False,
) -> dict[str, Any]:
    if not db_path.is_file():
        raise FileNotFoundError(f"Database file does not exist: {db_path}")

    out_dir.mkdir(parents=True, exist_ok=True)
    bundle_name = _safe_bundle_filename(db_path, export_branch)
    bundle_path = out_dir / bundle_name
    manifest_path = out_dir / "manifest.json"
    readme_path = out_dir / "README-DEBUG.md"

    if not overwrite:
        for existing in (bundle_path, manifest_path, readme_path):
            if existing.exists():
                raise FileExistsError(f"Destination already exists (pass --overwrite to replace): {existing}")

    if export_branch:
        mode = "branch-export"
        cmd = [
            pgarbor_bin,
            "branch",
            "export",
            export_branch,
            "--out",
            str(bundle_path),
            "--db",
            str(db_path),
            "--target-name",
            target_name,
        ]
        if include_snapshots:
            cmd.append("--include-snapshots")
        if overwrite:
            cmd.append("--overwrite")
        proc = subprocess.run(cmd, check=False, capture_output=True, text=True)
        if proc.returncode != 0:
            stderr = proc.stderr.strip() or proc.stdout.strip()
            raise RuntimeError(f"pgarbor branch export failed (rc={proc.returncode}): {stderr}")
        recorded_branch = export_branch
        recorded_target = target_name
    else:
        mode = "copy"
        tmp_copy = bundle_path.with_name(f".{bundle_path.name}.tmp.{os.getpid()}")
        try:
            shutil.copy2(db_path, tmp_copy)
            os.replace(tmp_copy, bundle_path)
        except BaseException:
            tmp_copy.unlink(missing_ok=True)
            raise
        recorded_branch = branch
        recorded_target = None

    stat_info = bundle_path.stat()
    sha256 = _sha256_file(bundle_path)
    captured_at = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")

    manifest: dict[str, Any] = {
        "schema_version": 1,
        "captured_at": captured_at,
        "mode": mode,
        "source_db": str(db_path),
        "bundle_file": bundle_name,
        "branch": recorded_branch,
        "target_branch_name": recorded_target,
        "include_snapshots": bool(include_snapshots) if export_branch else False,
        "exit_status": int(exit_status),
        "sha256": sha256,
        "size_bytes": int(stat_info.st_size),
        "pgarbor_version": _detect_pgarbor_version(pgarbor_bin),
        "note": note,
        "ci": _collect_ci_metadata(),
    }

    _atomic_write_text(manifest_path, json.dumps(manifest, indent=2, sort_keys=True) + "\n")
    _atomic_write_text(readme_path, _render_readme(manifest))
    return manifest


def _self_test() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        src_db = root / "sample.pga"
        payload = b"PGARBOR-TEST-DATA-0123456789" * 16
        src_db.write_bytes(payload)
        expected_sha = hashlib.sha256(payload).hexdigest()

        # 1. Whole-file copy mode
        copy_dir = root / "bundle-copy"
        manifest = capture_bundle(
            db_path=src_db,
            out_dir=copy_dir,
            branch="feature/login",
            exit_status=2,
            note="migration check failed",
        )
        assert manifest["mode"] == "copy"
        assert manifest["branch"] == "feature/login"
        assert manifest["exit_status"] == 2
        assert manifest["sha256"] == expected_sha
        assert manifest["size_bytes"] == len(payload)
        assert (copy_dir / "sample.pga").read_bytes() == payload

        loaded = json.loads((copy_dir / "manifest.json").read_text(encoding="utf-8"))
        assert loaded["sha256"] == expected_sha
        readme = (copy_dir / "README-DEBUG.md").read_text(encoding="utf-8")
        assert "pgarbor shell sample.pga --branch feature/login" in readme
        assert "pgarbor status sample.pga" in readme
        assert "pgarbor doctor sample.pga" in readme
        assert expected_sha in readme

        # 2. Refuse overwrite without flag
        try:
            capture_bundle(db_path=src_db, out_dir=copy_dir, overwrite=False)
        except FileExistsError:
            pass
        else:
            raise AssertionError("expected FileExistsError without overwrite=True")

        # 3. Export-branch mode with fake stub binary
        stub_bin = root / "fake-pgarbor"
        stub_args_file = root / "stub-args.json"
        stub_bin.write_text(
            "#!/usr/bin/env python3\n"
            "import json, pathlib, sys\n"
            "args = sys.argv[1:]\n"
            "if args[:2] == ['version', '--json']:\n"
            "    print(json.dumps({'version': '0.1.0-test'}))\n"
            "    raise SystemExit(0)\n"
            f"pathlib.Path({str(stub_args_file)!r}).write_text(json.dumps(args), encoding='utf-8')\n"
            "out_idx = args.index('--out') + 1\n"
            "pathlib.Path(args[out_idx]).write_bytes(b'EXPORTED-BRANCH-BYTES')\n",
            encoding="utf-8",
        )
        stub_bin.chmod(stub_bin.stat().st_mode | stat.S_IXUSR)

        export_dir = root / "bundle-export"
        exp_manifest = capture_bundle(
            db_path=src_db,
            out_dir=export_dir,
            export_branch="pr/42",
            target_name="repro",
            include_snapshots=True,
            pgarbor_bin=str(stub_bin),
            exit_status=137,
        )
        assert exp_manifest["mode"] == "branch-export"
        assert exp_manifest["branch"] == "pr/42"
        assert exp_manifest["target_branch_name"] == "repro"
        assert exp_manifest["include_snapshots"] is True
        assert exp_manifest["pgarbor_version"] == "0.1.0-test"
        assert exp_manifest["bundle_file"] == "sample-pr-42.pga"
        assert exp_manifest["size_bytes"] == len(b"EXPORTED-BRANCH-BYTES")
        assert exp_manifest["sha256"] == hashlib.sha256(b"EXPORTED-BRANCH-BYTES").hexdigest()

        recorded_args = json.loads(stub_args_file.read_text(encoding="utf-8"))
        assert recorded_args[:3] == ["branch", "export", "pr/42"]
        assert "--include-snapshots" in recorded_args
        assert "--target-name" in recorded_args and "repro" in recorded_args

        exp_readme = (export_dir / "README-DEBUG.md").read_text(encoding="utf-8")
        assert "pgarbor shell sample-pr-42.pga" in exp_readme
        assert "pgarbor status sample-pr-42.pga" in exp_readme
        assert "pgarbor doctor sample-pr-42.pga" in exp_readme

        # 4. Missing source DB raises
        try:
            capture_bundle(db_path=root / "does-not-exist.pga", out_dir=root / "missing")
        except FileNotFoundError:
            pass
        else:
            raise AssertionError("expected FileNotFoundError for missing source DB")

    print("ci_capture_pga.py self-test PASSED")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--db", type=Path, help="Path to source `.pga` database file")
    parser.add_argument("--out-dir", type=Path, help="Artifact bundle output directory")
    parser.add_argument("--branch", help="Branch label recorded in manifest when copying the whole `.pga` file")
    parser.add_argument("--export-branch", help="Export only this branch via `pgarbor branch export`")
    parser.add_argument("--target-name", default="main", help="Branch name inside exported `.pga` (default: main)")
    parser.add_argument("--include-snapshots", action="store_true", help="Include named snapshots when exporting")
    parser.add_argument("--pgarbor-bin", default="pgarbor", help="Path to `pgarbor` CLI binary")
    parser.add_argument("--exit-status", type=int, default=1, help="Failing CI step exit status (default: 1)")
    parser.add_argument("--note", help="Optional note describing the failure")
    parser.add_argument("--overwrite", action="store_true", help="Overwrite existing bundle files in --out-dir")
    parser.add_argument("--self-test", action="store_true", help="Run built-in unit tests and exit")
    args = parser.parse_args()

    if args.self_test:
        _self_test()
        return 0

    if args.db is None or args.out_dir is None:
        parser.error("--db and --out-dir are required unless --self-test is specified")

    manifest = capture_bundle(
        db_path=args.db,
        out_dir=args.out_dir,
        branch=args.branch,
        export_branch=args.export_branch,
        target_name=args.target_name,
        include_snapshots=args.include_snapshots,
        pgarbor_bin=args.pgarbor_bin,
        exit_status=args.exit_status,
        note=args.note,
        overwrite=args.overwrite,
    )
    print(json.dumps(manifest, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
