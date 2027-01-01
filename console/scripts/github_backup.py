# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"""Retrieve one scheduled backup. Only ciphertext and the manifest reach disk."""

import argparse
import hashlib
import io
import json
import os
import re
import subprocess
import sys
import tempfile
import time
import zipfile
from datetime import datetime
from pathlib import Path

WORKFLOW = "pgarbor-backup.yml"
FILES = {"manifest.json": 4096, "project.pga.age": 1048576 + 8192}
MAX_ARCHIVE = 2 * 1048576


def require(condition):
    if not condition:
        raise ValueError("Check failed")


def api(endpoint):
    result = subprocess.run(
        ["gh", "api", "--hostname", "github.com", endpoint],
        env={**os.environ, "GH_PROMPT_DISABLED": "1", "GH_NO_UPDATE_NOTIFIER": "1"},
        stdin=subprocess.DEVNULL,
        capture_output=True,
        timeout=25,
        check=True,
    )
    return result.stdout


def number(value):
    return type(value) is int and value > 0


def choose_run(root, options, request):
    if options.run:
        run = json.loads(request(f"{root}/runs/{options.run}"))
        require(str(run["id"]) == options.run and run["event"] in ("schedule", "workflow_dispatch"))
    else:
        # Filtering by success here would silently skip failed or unfinished backups.
        runs = json.loads(request(f"{root}/workflows/{WORKFLOW}/runs?branch=main&event=schedule&per_page=1"))
        run = runs["workflow_runs"][0]
        require(run["event"] == "schedule")
    require(run["path"] == ".github/workflows/" + WORKFLOW and run["head_branch"] == "main")
    require(run["repository"]["full_name"].lower() == options.repository.lower())
    require(number(run["repository"]["id"]) and run["head_repository"]["id"] == run["repository"]["id"])
    require(number(run["id"]) and number(run["run_attempt"]))
    require(run["status"] == "completed" and run["conclusion"] == "success")
    started = datetime.fromisoformat(run["run_started_at"]).timestamp()
    require(-120 <= time.time() - started <= options.max_age_hours * 3600)
    return run


def fetch_artifact(root, run, request):
    run_id = run["id"]
    name = f"pgarbor-backup-{run_id}-{run['run_attempt']}"
    items = json.loads(request(f"{root}/runs/{run_id}/artifacts?name={name}"))
    require(items["total_count"] == 1)
    (item,) = items["artifacts"]
    source = item["workflow_run"]
    require(source["id"] == run_id and source["head_sha"] == run["head_sha"])
    require(source["repository_id"] == run["repository"]["id"])
    require(item["name"] == name and number(item["id"]) and item["expired"] is False)
    require(0 < item["size_in_bytes"] <= MAX_ARCHIVE)
    archive = request(f"{root}/artifacts/{item['id']}/zip")
    require(len(archive) == item["size_in_bytes"])
    require(item["digest"] == "sha256:" + hashlib.sha256(archive).hexdigest())
    return archive


def unpack(archive, connection, directory):
    with zipfile.ZipFile(io.BytesIO(archive)) as bundle:
        require(sorted(bundle.namelist()) == sorted(FILES))
        # Never extract paths or permissions supplied by the ZIP.
        for name, limit in FILES.items():
            info = bundle.getinfo(name)
            require(info.orig_filename == name and 0 < info.file_size <= limit)
            require(info.compress_type in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED))
            with bundle.open(info) as source:
                data = source.read(limit + 1)
            require(len(data) == info.file_size)
            if name == "manifest.json":
                require(json.loads(data)["connection"] == connection)
            with (directory / name).open("xb") as output:
                output.write(data)


def arguments(args):
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("repository", metavar="OWNER/REPO")
    parser.add_argument("connection", metavar="CONNECTION_ID")
    parser.add_argument("key", metavar="KEY_FILE")
    parser.add_argument("--checks", help="Local trusted SQL assertions JSON")
    parser.add_argument("--max-age-hours", type=int, default=36)
    parser.add_argument("--prometheus", action="store_true")
    pins = parser.add_argument_group("specific run (supply all three)")
    for field in ("run", "sha256", "revision"):
        pins.add_argument("--" + field)
    opts = parser.parse_args(args)
    require(re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9-]{0,38}/[A-Za-z0-9_.-]{1,100}", opts.repository))
    require(opts.repository.split("/")[1] not in (".", ".."))
    require(re.fullmatch(r"[a-f0-9]{8}(-[a-f0-9]{4}){3}-[a-f0-9]{12}", opts.connection))
    require(1 <= opts.max_age_hours <= 99999)
    if any(x is not None for x in (opts.run, opts.sha256, opts.revision)):
        require(re.fullmatch(r"[1-9][0-9]{0,19}", opts.run or ""))
        require(re.fullmatch(r"[1-9][0-9]{0,19}", opts.revision or ""))
        require(re.fullmatch(r"[a-f0-9]{64}", opts.sha256 or ""))
    return opts


def main(args, request=api):
    stage = "arguments"
    try:
        opts = arguments(args)
        root = f"repos/{opts.repository}/actions"
        stage = "github-run"
        run = choose_run(root, opts, request)
        stage = "github-artifact"
        archive = fetch_artifact(root, run, request)
        stage = "archive"
        with tempfile.TemporaryDirectory(prefix="pgarbor-verify-") as temp:
            unpack(archive, opts.connection, Path(temp))
            stage = "verifier"
            command = [
                "node",
                str(Path(__file__).with_name("verify-backup.mjs")),
                temp,
                opts.key,
                "--max-age-hours",
                str(opts.max_age_hours),
            ]
            if opts.run:
                command.extend(["--revision", opts.revision, "--sha256", opts.sha256])
            if opts.checks is not None:
                command.extend(["--checks", opts.checks])
            if opts.prometheus:
                command.append("--prometheus")
            result = subprocess.run(
                command,
                check=False,
                capture_output=True,
                timeout=75,
                stdin=subprocess.DEVNULL,
                env={"PATH": os.environ["PATH"]},
            )
            require(result.returncode in (0, 1) and result.stdout)
        sys.stdout.write(result.stdout.decode("utf-8"))
        return result.returncode
    except Exception:  # noqa: BLE001 — never expose upstream bodies, local paths or credential errors
        now = int(time.time())
        if "--prometheus" in args:
            print("pgarbor_backup_verify_success 0")
            print(f"pgarbor_backup_verify_timestamp_seconds {now}")
        else:
            print(json.dumps({"ok": False, "stage": stage, "checked": now}))
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
