# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"""Selection rules shared by GitHub Actions and the operator reconciler."""
import re

PROJECT = "prj_PIz1a6Mn55zShIULqgYKgVjRUs7H"


def preview(row, key="uid"):
    """Validate list (uid) and detail (id) responses. Missing targets fail closed."""
    meta = row.get("meta")
    return (
        row.get("projectId") == PROJECT
        and row.get("name") == "pgarbor-previews"
        and row.get("target", "unknown") in (None, "preview")
        and isinstance(meta, dict)
        and isinstance(meta.get("pgarborPR"), str)
        and bool(re.fullmatch(r"[1-9][0-9]*", meta["pgarborPR"]))
        and isinstance(meta.get("revision"), str)
        and bool(re.fullmatch(r"[a-f0-9]{40}", meta["revision"]))
        and isinstance(row.get(key), str)
        and bool(re.fullmatch(r"dpl_[A-Za-z0-9]+", row[key]))
    )


def matches(current, uid, number, revision):
    return (preview(current, "id") and current["id"] == uid
            and current["meta"]["pgarborPR"] == str(number)
            and current["meta"]["revision"] == revision)
