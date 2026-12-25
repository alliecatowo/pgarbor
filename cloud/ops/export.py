"""Aggregate events into a local JSON Lines file. No tenant IDs or SQL."""

import argparse
import json
import sqlite3
from contextlib import closing
from pathlib import Path


def aggregate(root, start, end):
    if end <= start:
        raise ValueError("Choose a non-empty UTC interval")
    uri = (Path(root).resolve() / "teams.sqlite").as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        for action, outcome, count, total in db.execute(
            """
            SELECT action,outcome,count(*),sum(ms) FROM events
            WHERE at>=? AND at<? GROUP BY action,outcome ORDER BY action,outcome
        """,
            (start, end),
        ):
            yield {
                "version": 1,
                "start": start,
                "end": end,
                "action": action,
                "outcome": outcome,
                "operations": count,
                "total_ms": total,
            }


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("root")
    parser.add_argument("start", type=int)
    parser.add_argument("end", type=int)
    args = parser.parse_args()
    for row in aggregate(args.root, args.start, args.end):
        print(json.dumps(row))
