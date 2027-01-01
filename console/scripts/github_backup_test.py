# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"""Exercise the GitHub reader with the local recovery drill's temporary files."""

import contextlib
import hashlib
import io
import json
import runpy
import sys
import zipfile
from datetime import UTC, datetime
from pathlib import Path

main = runpy.run_path(str(Path(__file__).with_name("github_backup.py")))["main"]
directory = Path(sys.argv[1])
connection = "00000000-0000-0000-0000-000000000001"
repository = "team/backups"
manifest = json.loads((directory / "manifest.json").read_text())
origin = {"id": 4, "full_name": repository}
run = {
    "id": 42,
    "run_attempt": 2,
    "head_sha": "a" * 40,
    "head_branch": "main",
    "repository": origin,
    "head_repository": origin,
    "path": ".github/workflows/pgarbor-backup.yml",
    "event": "schedule",
    "status": "completed",
    "conclusion": "success",
    "run_started_at": datetime.now(UTC).isoformat(),
}


def exercise(*, changes=None, artifact=None, wrong=False, extra=False, pins=None, expected=None):
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w") as out:
        out.writestr("project.pga.age", (directory / "project.pga.age").read_bytes())
        out.writestr("manifest.json", json.dumps({**manifest, "connection": "other" if wrong else connection}))
        if extra:
            out.writestr("unrequested", "unexpected")
    archive = buffer.getvalue()
    item = {
        "id": 77,
        "name": "pgarbor-backup-42-2",
        "expired": False,
        "size_in_bytes": len(archive),
        "digest": "sha256:" + hashlib.sha256(archive).hexdigest(),
        "workflow_run": {"id": 42, "head_sha": run["head_sha"], "repository_id": 4},
        **(artifact or {}),
    }

    def api(endpoint):
        base = "repos/team/backups/actions"
        current = {**run, **(changes or {})}
        if endpoint == base + "/workflows/pgarbor-backup.yml/runs?branch=main&event=schedule&per_page=1":
            return json.dumps({"workflow_runs": [current, run]})
        if endpoint == base + "/runs/42":
            return json.dumps(current)
        if endpoint == base + "/runs/42/artifacts?name=pgarbor-backup-42-2":
            return json.dumps({"total_count": 1, "artifacts": [item]})
        if endpoint == base + "/artifacts/77/zip":
            return archive
        raise AssertionError()

    args = [
        repository,
        connection,
        str(directory / "identity"),
        "--checks",
        str(directory / "trusted.json"),
        *(pins or []),
    ]
    output = io.StringIO()
    with contextlib.redirect_stdout(output):
        result = main(args, api)
    report = json.loads(output.getvalue())
    assert connection not in output.getvalue() and str(directory) not in output.getvalue()
    if expected:
        assert result == 1 and report["stage"] == expected, report
    else:
        assert result == 0 and report["checks"] == 2 and report["branches"] == 2, report


exercise()
exercise(
    changes={"event": "workflow_dispatch"}, pins=["--run", "42", "--revision", "52", "--sha256", manifest["sha256"]]
)
exercise(pins=["--run", "42"], expected="arguments")
for change in (
    {"status": "queued"},
    {"conclusion": "failure"},
    {"conclusion": "skipped"},
    {"head_branch": "other"},
    {"event": "workflow_dispatch"},
    {"run_started_at": "2020-01-01T00:00:00Z"},
    {"head_repository": {"id": 5}},
):
    exercise(changes=change, expected="github-run")
for invalid in (
    {"expired": True},
    {"name": "pgarbor-backup-42-1"},
    {"digest": "wrong"},
    {"size_in_bytes": 2**24},
    {"workflow_run": {"id": 43}},
):
    exercise(artifact=invalid, expected="github-artifact")
exercise(wrong=True, expected="archive")
exercise(extra=True, expected="archive")
