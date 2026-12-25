import os
import tempfile
import unittest
from unittest.mock import patch

from control import Workspace
from repositories import resolve
from web import app_for


class SyncTest(unittest.TestCase):
    @patch("repositories.lookup")
    def test_scoping(self, lookup):
        with self.assertRaises(ValueError):
            resolve("org/api#1 other/app#2", {"org/api"})
        lookup.assert_not_called()
        lookup.return_value = {
            "base": "org/api",
            "source": "other/api",
            "state": "open",
            "number": 1,
            "sha": "a" * 40,
        }
        with self.assertRaises(ValueError):
            resolve("org/api#1", {"org/api"})

    @patch("repositories.lookup")
    def test_closed_head_stops_resolution(self, lookup):
        lookup.side_effect = [
            {"base": "org/api", "number": 1, "state": "closed"},
            TimeoutError(),
        ]
        self.assertEqual(
            resolve("org/web#2 org/api#1", {"org/api", "org/web"}),
            ("org/api#1 org/web#2", None),
        )
        lookup.assert_called_once_with("org/api", 1)

    def test_revision_lifecycle(self):
        sha = "a" * 40
        state = "open"

        def get(repo, n):
            return {
                "base": repo,
                "source": repo,
                "state": state,
                "number": n,
                "sha": sha,
            }

        with (
            tempfile.TemporaryDirectory() as root,
            patch.dict(os.environ, PGARBOR_GITHUB_REPOS="org/web org/api"),
            patch("repositories.lookup", side_effect=get),
        ):
            app = app_for(root, local=True)
            app.config.update(TESTING=True, WTF_CSRF_ENABLED=False)
            c = app.test_client()
            url = c.post("/teams", data={"name": "Orchard"}).location
            c.post(url + "/project")
            w = Workspace(root + url.replace("/teams", ""), "team")
            try:
                project = w.db.execute("SELECT id FROM projects").fetchone()[0]

                def sync():
                    r = c.post(
                        url + "/sync",
                        data={"project": project, "refs": "org/web#1 org/api#2"},
                        follow_redirects=True,
                    )
                    self.assertEqual(r.status_code, 200)
                    return w.db.execute(
                        "SELECT name FROM previews WHERE closed=0 ORDER BY rowid"
                    ).fetchall()

                first = sync()
                self.assertEqual(len(first), 1)
                self.assertEqual(sync(), first)
                self.assertIn(sha.encode(), c.get(url).data)
                sha = "b" * 40
                self.assertEqual(len(sync()), 2)
                state = "closed"
                self.assertEqual(sync(), first)
                self.assertEqual(sync(), first)
                state = "open"
                self.assertEqual(len(sync()), 2)
            finally:
                w.close()
