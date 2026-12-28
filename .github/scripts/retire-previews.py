# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"""Reconcile PGArbor previews via authenticated GitHub and Vercel CLIs."""
import argparse
from collections import defaultdict
import json
import subprocess

from preview_guard import PROJECT, matches, preview

SCOPE = "allie-juan-studios"


def vercel(path, *flags):
    return json.loads(subprocess.check_output(
        ["vercel", "api", path, "--scope", SCOPE, *flags], timeout=60))


def deployments():
    path = f"/v6/deployments?projectId={PROJECT}&limit=100"
    cursor = ""
    while True:
        data = vercel(path + cursor)
        yield from data["deployments"]
        until = data.get("pagination", {}).get("next")
        if not until:
            break
        cursor = "&until=" + str(int(until))


def candidates(items, get_pr):
    groups = defaultdict(list)
    for row in items:
        if preview(row):
            groups[int(row["meta"]["pgarborPR"])].append(row)
    for number, rows in groups.items():
        pr = get_pr(number)
        snapshot = (pr["state"],pr["head"]["sha"],pr.get("updated_at"))
        if pr["state"] == "closed":
            yield from ((r,snapshot) for r in rows)
        elif pr["state"] == "open":
            current = [r for r in rows if r.get("readyState") == "READY"
                       and r["meta"]["revision"] == pr["head"]["sha"]]
            if current:
                newest = max(current, key=lambda r: r["created"])
                yield from ((r,snapshot) for r in rows if r["created"] < newest["created"])


def get_pr(number):
    return json.loads(subprocess.check_output(
        ["gh", "api", f"repos/alliecatowo/pgarbor/pulls/{number}"], timeout=30))


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--apply", action="store_true")
    args = parser.parse_args()
    selected = list(candidates(list(deployments()), get_pr))
    if not selected:
        print("No obsolete tagged previews found.")
    for item, snapshot in selected:
        uid = item["uid"]
        if args.apply:
            # Recheck the deployment target immediately before deletion.
            current = vercel("/v13/deployments/" + uid)
            if not matches(current, uid, item["meta"]["pgarborPR"], item["meta"]["revision"]):
                raise RuntimeError("Preview identity changed. Run the inventory again.")
            pr = get_pr(int(item["meta"]["pgarborPR"]))
            if (pr["state"],pr["head"]["sha"],pr.get("updated_at")) != snapshot:
                raise RuntimeError("PR changed. Run the inventory again.")
            subprocess.run(["vercel", "remove", uid, "--scope", SCOPE,
                            "--confirm-name", uid], timeout=60, check=True)
        print("Retired" if args.apply else "Would retire", uid)
