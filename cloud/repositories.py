"""Operator-only, read-only GitHub resolution. No checkout or execution of PR code."""

import json
import re
import subprocess


def lookup(repo, number):
    raw = subprocess.check_output(
        [
            "gh",
            "api",
            "--hostname",
            "github.com",
            f"repos/{repo}/pulls/{number}",
            "--jq",
            "{state,number,base:.base.repo.full_name,source:.head.repo.full_name,sha:.head.sha}",
        ],
        timeout=8,
        stderr=subprocess.DEVNULL,
    )
    return json.loads(raw)


def resolve(text, allowed):
    refs = sorted(set(text.lower().split()))
    if not 1 <= len(refs) <= 10:
        raise ValueError("Provide 1–10 repository references")
    requests = []
    for ref in refs:
        match = re.fullmatch(r"([a-z0-9-]+/[a-z0-9_.-]+)#([1-9][0-9]{0,9})", ref)
        if (
            not match
            or match[1] not in allowed
            or match[1].split("/")[1] in (".", "..")
        ):
            raise ValueError("Repository outside operator allowlist")
        requests.append((match[1], int(match[2])))
    revisions = []
    closed = False
    for repo, number in requests:
        pr = lookup(repo, number)
        if (
            not isinstance(pr, dict)
            or pr.get("number") != number
            or str(pr.get("base")).lower() != repo
            or pr.get("state") not in ("open", "closed")
        ):
            raise ValueError("Inconsistent GitHub response")
        if pr["state"] == "closed":
            closed = True
            continue
        if str(pr.get("source")).lower() != repo or not re.fullmatch(
            r"[0-9a-f]{40}", str(pr.get("sha"))
        ):
            raise ValueError(
                "Only same-repository heads with an exact revision are eligible"
            )
        revisions.append(pr["sha"])
    return " ".join(refs), None if closed else " ".join(revisions)
