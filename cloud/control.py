"""Single-operator local rehearsal of a managed preview. No network or customer input."""
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import time
import uuid

from billing import PLANS


class Workspace:
    """One trusted workspace directory and one plan per instance."""

    def __init__(self, root, plan="builder", clock=time.time):
        self.plan = PLANS[plan]
        self.clock = clock
        self.root = Path(root).resolve()
        self.root.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.db = sqlite3.connect(self.root / "control.sqlite")
        self.db.executescript("""
          CREATE TABLE IF NOT EXISTS projects (id TEXT PRIMARY KEY);
          CREATE TABLE IF NOT EXISTS previews (
            project TEXT, request TEXT, name TEXT UNIQUE, branch_id TEXT, expires REAL,
            closed INTEGER DEFAULT 0, PRIMARY KEY(project, request));
          CREATE TABLE IF NOT EXISTS usage (
            project TEXT, kind TEXT, at REAL, elapsed_ms INTEGER, bytes INTEGER);
        """)

    def close(self):
        self.db.close()

    def path(self, project):
        if not self.db.execute("SELECT 1 FROM projects WHERE id=?", (project,)).fetchone():
            raise KeyError("Unknown project")
        return self.root / (project + ".pga")

    def run(self, project, *args, sql=None):
        start = time.monotonic()
        result = subprocess.run([os.getenv("PGARBOR_BIN", "pgarbor"), "--json", *map(str,args)],
                                input=sql, capture_output=True, text=True, timeout=30)
        if result.returncode:
            raise RuntimeError(f"{args[0]} failed with exit {result.returncode}")
        report = json.loads(result.stdout)
        self.db.execute("INSERT INTO usage VALUES(?,?,?,?,?)",
                        (project, args[0], self.clock(), round((time.monotonic()-start)*1000),
                         self.path(project).stat().st_size))
        return report

    def create(self):
        project = uuid.uuid4().hex
        with self.db:
            self.db.execute("BEGIN IMMEDIATE")
            if self.db.execute("SELECT count(*) FROM projects").fetchone()[0] >= self.plan["projects"]:
                raise ValueError("Project quota reached")
            self.db.execute("INSERT INTO projects VALUES(?)", (project,))
            self.run(project, "init", self.path(project))
        return project

    def fork(self, project, request, ttl=86400):
        if not request or not 0 < ttl <= 7*86400:
            raise ValueError("Supply a request key and a lifetime up to seven days")
        with self.db:
            self.db.execute("BEGIN IMMEDIATE")
            path = self.path(project)
            prior = self.db.execute("SELECT name, expires, closed FROM previews WHERE project=? AND request=?",
                                    (project, request)).fetchone()
            if prior:
                if prior[2] or prior[1] <= self.clock():
                    raise ValueError("Preview expired. Use a fresh request key.")
                return prior[0]
            if self.db.execute("SELECT count(*) FROM previews WHERE closed=0").fetchone()[0] >= self.plan["previews"]:
                raise ValueError("Preview quota reached")
            branch = "preview-" + uuid.uuid4().hex
            info = self.run(project, "branch", "create", branch, "--from", "main", "--db", path)
            self.db.execute("INSERT INTO previews VALUES(?,?,?,?,?,0)",
                            (project, request, branch, info["id"], self.clock()+ttl))
        return branch

    def _check(self, project, name):
        path = self.path(project)
        if name != "main":
            row = self.db.execute("SELECT branch_id,expires FROM previews WHERE project=? AND name=? AND closed=0",
                                  (project, name)).fetchone()
            if not row or row[1] <= self.clock():
                raise KeyError("Preview unavailable")
            self._verify_id(project, name, row[0])
        return path

    def _verify_id(self, project, name, expected):
        branches = self.run(project, "branch", "list", "--db", self.path(project))["branches"]
        if not any(b["id"] == expected and b["name"] == name and not b["is_default"] for b in branches):
            raise RuntimeError("Branch identity changed. Reconcile before proceeding.")

    def query(self, project, sql, branch="main"):
        with self.db:
            self.db.execute("BEGIN IMMEDIATE")
            return self.run(project, "exec", self._check(project, branch), "-b", branch,
                            "--command-stdin", sql=sql)["statements"]

    def export(self, project, branch):
        with self.db:
            self.db.execute("BEGIN IMMEDIATE")
            path = self._check(project, branch)
            dest = self.root / ("export-" + uuid.uuid4().hex + ".pga")
            self.run(project, "branch", "export", branch, "--db", path, "--out", dest)
            self.run(project, "verify", dest)
            return dest

    def expire(self):
        total = 0
        for project, name, identity in self.db.execute(
                "SELECT project,name,branch_id FROM previews WHERE closed=0 AND expires<=?", (self.clock(),)).fetchall():
            with self.db:
                self.db.execute("BEGIN IMMEDIATE")
                if not self.db.execute("UPDATE previews SET closed=1 WHERE name=? AND closed=0", (name,)).rowcount:
                    continue
                self._verify_id(project, name, identity)
                self.run(project, "branch", "delete", name, "--yes", "--db", self.path(project))
                total += 1
        return total

    def restore_copy(self, snapshot):
        """Restore a locally generated export into a new project, never overwrite a file."""
        import shutil
        snapshot = Path(snapshot)
        if snapshot.parent != self.root or snapshot.is_symlink() or not snapshot.name.startswith("export-"):
            raise ValueError("Expected a local export")
        project = uuid.uuid4().hex
        with self.db:
            self.db.execute("BEGIN IMMEDIATE")
            if self.db.execute("SELECT count(*) FROM projects").fetchone()[0] >= self.plan["projects"]:
                raise ValueError("Project quota reached")
            self.db.execute("INSERT INTO projects VALUES(?)", (project,))
            dest = self.path(project)
            output = dest.open("xb")
            try:
                with output, snapshot.open("rb") as source:
                    shutil.copyfileobj(source, output)
                self.run(project, "verify", dest)
            except Exception:
                dest.unlink(missing_ok=True)
                raise
        return project

    def retire(self, project, name):
        """Soft-delete one tracked branch after verifying its original identity."""
        with self.db:
            self.db.execute("BEGIN IMMEDIATE")
            row = self.db.execute(
                "SELECT branch_id FROM previews WHERE project=? AND name=? AND closed=0 AND request LIKE 'github:%'",
                (project, name)).fetchone()
            if not row:
                return
            self._verify_id(project, name, row[0])
            self.run(project, "branch", "delete", name, "--yes", "--db", self.path(project))
            self.db.execute("UPDATE previews SET closed=1 WHERE project=? AND name=?", (project,name))
