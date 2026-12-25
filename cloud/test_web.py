import os
import tempfile
import unittest
from unittest.mock import patch

from control import Workspace
from web import app_for


class WebTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = directory.name
        self.app = app_for(self.root, local=True)
        self.app.config.update(TESTING=True, WTF_CSRF_ENABLED=False)
        self.c = self.app.test_client()
        self.url = self.c.post("/teams", data={"name": "Orchard"}).location
        self.team = self.url.split("/")[-1]

    def test_membership(self):
        with patch.dict(
            os.environ,
            {
                "OIDC_ISSUER": "https://accounts.example.org",
                "PUBLIC_ORIGIN": "https://test.example.org",
                "OIDC_TEAM_CREATORS": "[]",
                "OIDC_CLIENT_ID": "test",
                "OIDC_CLIENT_SECRET": "test",
            },
        ):
            app = app_for(self.root)
        app.config.update(
            TESTING=True,
            WTF_CSRF_ENABLED=False,
            SERVER_NAME="test.example.org",
            PREFERRED_URL_SCHEME="https",
        )
        c = app.test_client()
        self.assertEqual(c.get(self.url).location, "/login")
        failure = c.get("/callback?error=access_denied")
        self.assertEqual(failure.status_code, 401)
        mounted = c.get("/callback?error=access_denied", environ_overrides={"SCRIPT_NAME": "/workspace"})
        self.assertIn(b'href="/workspace/login"', mounted.data)
        self.assertEqual(failure.headers["Referrer-Policy"], "same-origin")
        with c.session_transaction() as s:
            s["actor"] = "reviewer"
        self.assertEqual(c.get(self.url).status_code, 404)
        self.assertEqual(c.post("/teams", data={"name": "rogue"}).status_code, 403)
        for role in ["viewer", "editor", "revoke"]:
            self.c.post(self.url + "/grant", data={"subject": "reviewer", "role": role})
            self.assertEqual(
                c.get(self.url).status_code, 404 if role == "revoke" else 200
            )
            self.assertEqual(
                c.post(self.url + "/project").status_code,
                {"viewer": 403, "editor": 302, "revoke": 404}[role],
            )
            self.assertIn(c.post(self.url + "/grant").status_code, [403, 404])
            self.assertEqual(c.post(self.url + "/download").status_code, 404 if role == "revoke" else 403)
            self.assertEqual(c.get(self.url + "/usage.json").status_code, 404 if role == "revoke" else 403)

    def test_rehearsal(self):
        self.c.post(self.url + "/project")
        w = Workspace(self.root + "/" + self.team, "team")
        self.addCleanup(w.close)
        project = w.db.execute("SELECT id FROM projects").fetchone()[0]
        w.query(project, "CREATE TABLE trees(n int); INSERT INTO trees VALUES(7)")
        for _ in range(2):
            self.c.post(
                self.url + "/preview",
                data={
                    "project": project,
                    "refs": "org/api#9 org/web#4",
                    "revision": "abc",
                },
            )
        [(branch,)] = w.db.execute("SELECT name FROM previews").fetchall()
        w.query(project, "UPDATE trees SET n=42", branch)
        self.c.post(self.url + "/recover", data={"project": project, "branch": branch})
        copy = w.db.execute(
            "SELECT id FROM projects WHERE id!=?", (project,)
        ).fetchone()[0]
        self.assertEqual(w.query(copy, "SELECT n FROM trees")[0]["rows"], [[42]])
        self.assertEqual(w.query(project, "SELECT n FROM trees")[0]["rows"], [[7]])
        self.assertIn(b"org/api#9", self.c.get(self.url).data)
        self.assertEqual(self.c.get("/metrics").status_code, 403)
        with patch.dict(os.environ, {"PGARBOR_METRICS_TOKEN": "test"}):
            m = self.c.get("/metrics", headers={"Authorization": "Bearer test"})
            self.assertIn(b"pgarbor_operations_total", m.data)
            self.assertNotIn(project.encode(), m.data)
        from ops.export import aggregate

        rows = list(aggregate(self.root, 0, 4000000000))
        self.assertEqual(sum(row["operations"] for row in rows), 4)
        self.assertNotIn(self.team, str(rows))

    def test_failed_restore_cleans_up(self):
        w = Workspace(self.root + "/" + self.team, "team")
        self.addCleanup(w.close)
        snapshot = w.root / "export-invalid.pga"
        snapshot.write_bytes(b"truncated fixture")
        with patch.object(w, "run", side_effect=RuntimeError("verify failed")):
            with self.assertRaisesRegex(RuntimeError, "verify failed"):
                w.restore_copy(snapshot)
        self.assertEqual(list(w.root.glob("*.pga")), [snapshot])
        self.assertEqual(w.db.execute("SELECT count(*) FROM projects").fetchone()[0], 0)

    def test_csrf(self):
        self.app.config["WTF_CSRF_ENABLED"] = True
        self.assertEqual(self.c.post(self.url + "/project").status_code, 400)

    def test_download(self):
        w = Workspace(self.root + "/" + self.team, "team")
        self.addCleanup(w.close)
        p = w.create()
        branch = w.fork(p, "github:one")
        w.query(p, "CREATE TABLE fruit(n int); INSERT INTO fruit VALUES(42)", branch)
        report = self.c.get(self.url + "/usage.json").get_json()
        self.assertEqual(report["due_usd_cents"], 0)
        self.assertTrue(report["simulation"])
        self.assertNotIn(p, str(report))
        self.assertIn(b"Download preview", self.c.get(self.url).data)
        data = {"project": p, "branch": branch}
        url = self.c.post("/teams", data={"name": "Other"}).location
        self.assertEqual(self.c.post(url + "/download", data=data).status_code, 302)
        with self.c.post(self.url + "/download", data=data) as download:
            self.assertEqual(download.status_code, 200)
            self.assertEqual(download.headers["Cache-Control"], "no-store")
            self.assertFalse(list(w.root.glob("export-*")))
            file = w.root / "export-downloaded.pga"
            file.write_bytes(download.data)
        restored = w.restore_copy(file)
        self.assertEqual(w.query(restored, "SELECT * FROM fruit")[0]["rows"], [[42]])
        w.retire(p, branch)
        self.assertEqual(self.c.post(self.url + "/download", data=data).status_code, 302)
