# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"""Publish only case paths, transport, verdicts and authored quarantine notes."""
import json
import platform
import sys
from collections import Counter, defaultdict
from datetime import datetime, timezone
from pathlib import Path

from pgarbor_harness.cases.loader import load_corpus


def publish(out: Path, revision: str):
    root = Path(__file__).resolve().parents[1]
    summary_file = out / "summary.json"
    summary = json.loads(summary_file.read_text())
    corpus = load_corpus(root / "tests/cases", root)
    pending = {case.id: case for case in corpus.cases}
    if (corpus.invalid or summary["invalid_files"] or
            len(pending) != len(corpus.cases) or summary["selected"] != len(pending)):
        raise ValueError("Need one full, validated corpus run")
    families = defaultdict(Counter)
    groups = defaultdict(list)
    issues = {}
    for line in (out / "results.jsonl").read_text().splitlines():
        row = json.loads(line)
        case = pending.pop(row["case_id"])
        outcome = row["outcome"]
        if case.family != row["family"] or row["selected"] != 1:
            raise ValueError(case.id)
        families[case.family].update({
            "selected": 1, "reference_valid": int(row["reference_valid"]),
            "executed": int(row["executed"]), outcome: 1,
        })
        path = Path(case.path).relative_to("tests/cases").as_posix()
        if outcome == "PASS":
            if (not row["executed"] or not row["reference_valid"] or
                    row["transport"] not in {"embedded", "server"}):
                raise ValueError(case.id)
            group = row["transport"]
        else:
            group = "open"
            issues[path] = case.quarantine["reason"] if case.quarantine else outcome
        groups[group].append(path)
    if pending or dict(families) != summary["families"]:
        raise ValueError("Incomplete or inconsistent ledger")
    report = {
        "revision": revision,
        "platform": ("macOS" if platform.system() == "Darwin" else platform.system()) + " " + platform.machine(),
        "date": datetime.fromtimestamp(summary_file.stat().st_mtime, timezone.utc).date().isoformat(),
        "issues": issues,
        **{key: sorted(groups[key]) for key in ("open", "embedded", "server")},
    }
    target = root / "console/app/(site)/compatibility/report.json"
    target.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n")
    print({key: len(paths) for key, paths in groups.items()})


if __name__ == "__main__":
    publish(Path(sys.argv[1]), sys.argv[2])
