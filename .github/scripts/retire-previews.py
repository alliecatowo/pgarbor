# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"""Reconcile PGArbor previews via authenticated GitHub and Vercel CLIs."""
import argparse
from collections import defaultdict
import json
import re
import subprocess

PROJECT = "prj_PIz1a6Mn55zShIULqgYKgVjRUs7H"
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
        meta = row.get("meta") or {}
        number = meta.get("pgarborPR", "")
        if (row.get("target") not in (None, "preview") or row.get("name") != "pgarbor-previews"
                or row.get("projectId") != PROJECT or not re.fullmatch(r"[1-9][0-9]*", str(number))
                or not re.fullmatch(r"[a-f0-9]{40}", meta.get("revision", ""))
                or not re.fullmatch(r"dpl_[A-Za-z0-9]+", row["uid"])):
            continue
        groups[int(number)].append(row)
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
    for item, snapshot in candidates(list(deployments()), get_pr):
        uid = item["uid"]
        if args.apply:
            # Recheck the deployment target immediately before deletion.
            current = vercel("/v13/deployments/" + uid)
            if (current["projectId"] != PROJECT or current.get("target") not in (None, "preview")
                    or current.get("meta", {}).get("pgarborPR") != item["meta"]["pgarborPR"]):
                continue
            pr = get_pr(int(item["meta"]["pgarborPR"]))
            if (pr["state"],pr["head"]["sha"],pr.get("updated_at")) != snapshot:
                continue
            response = vercel("/v13/deployments/" + uid, "-X", "DELETE", "--dangerously-skip-permissions")
            if response.get("state") != "DELETED":
                raise RuntimeError("Vercel did not confirm deletion")
        print("Retired" if args.apply else "Would retire", uid)
