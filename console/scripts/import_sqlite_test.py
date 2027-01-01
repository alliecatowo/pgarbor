# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import import_snapshot


class ImportTest(unittest.TestCase):
    def test_copy(self):
        with tempfile.TemporaryDirectory() as root:
            source = Path(root) / "orders #1.db"
            output = Path(root) / "test.pga"
            db = sqlite3.connect(source)
            db.executescript("""
                CREATE TABLE orders (id INTEGER PRIMARY KEY, label TEXT);
                CREATE TABLE empty (code TEXT NOT NULL);
                CREATE TABLE duplicates (b INT, a TEXT);
                CREATE TABLE composite (a INT, b TEXT, PRIMARY KEY(b,a));
                INSERT INTO composite VALUES (1,'one'),(1,'two');
                CREATE VIEW summary AS SELECT * FROM orders;
                CREATE TABLE bad (x INTEGER);
                INSERT INTO bad VALUES ('no');
                CREATE TABLE big (x INT);
                CREATE TABLE binary (data BLOB);
                CREATE TABLE nul (data TEXT);
                INSERT INTO nul VALUES (char(0));
                CREATE TABLE missing (id TEXT PRIMARY KEY);
                INSERT INTO missing VALUES (NULL);
            """)
            secret = "O'Brien\\\n💚; $pga$ '); DROP TABLE orders; --"
            db.executemany(
                "INSERT INTO orders VALUES (?, ?)", [(-(2**63), secret), (2**63 - 1, "001"), (0, None), (1, "")]
            )
            db.executemany("INSERT INTO duplicates VALUES (?,?)", [(1, "1")] * 1000)
            db.executemany("INSERT INTO big VALUES (?)", [(1,)] * 1001)
            db.commit()
            db.close()
            before = source.read_bytes()

            def invoke(*args, ok=False):
                result = subprocess.run(
                    [sys.executable, "-I", import_snapshot.__file__, "sqlite", source, *args],
                    check=False,
                    capture_output=True,
                    text=True,
                )
                self.assertNotIn(secret, result.stdout + result.stderr)
                self.assertEqual(result.returncode, 0 if ok else 1, result.stdout + result.stderr)
                return result.stdout

            catalog = json.loads(invoke("orders", "binary", "--list-columns", ok=True))
            self.assertTrue(catalog[0]["columns"][0]["key"])
            self.assertIsNone(catalog[1]["columns"][0]["type"])
            reduced = Path(root) / "selected.pga"
            for args in [
                ["orders", "empty", "--columns", "orders=id"],
                ["orders", "--columns", "orders=id", "--columns", "orders=label"],
                ["orders", "--columns", "orders=ID"],
                ["orders", "--columns", "orders=id,id"],
                ["orders", "--columns", "orders=id,unknown"],
                ["orders", "--columns", "orders=id;"],
                ["orders", "--columns", "orders=label"],
                ["composite", "--columns", "composite=a"],
                ["orders", "--list-columns"],
            ]:
                invoke(*args, "--output", reduced)
                self.assertFalse(reduced.exists())
            report = invoke("orders", "--columns", "orders=id", "--output", reduced, ok=True)
            self.assertNotIn("label", report)
            self.assertNotIn(b"O'Brien", reduced.read_bytes())
            self.assertEqual(
                json.loads(
                    import_snapshot.run("exec", reduced, "--format", "json", "-c", "SELECT * FROM orders WHERE id=1")
                ),
                [{"id": 1}],
            )
            with sqlite3.connect(source) as reader:
                reader.set_authorizer(
                    lambda op, t, c, *rest: (
                        sqlite3.SQLITE_DENY
                        if op == sqlite3.SQLITE_READ and (t, c) == ("orders", "label")
                        else sqlite3.SQLITE_OK
                    )
                )
                fields, records = import_snapshot.sqlite_table(reader, "orders", {"id"})
                self.assertEqual(len(list(records)), 4)
                self.assertEqual(len(fields), 1)
            reader.close()
            self.assertIn("Inspection only", invoke("orders", ok=True))
            for table in ("summary", "bad", "binary", "nul", "big", "missing", "no_such", "x;"):
                invoke("orders", table, "--output", output)
                self.assertFalse(output.exists())
            with (
                patch.object(import_snapshot, "run", side_effect=[None, None, b"[]"]),
                patch.object(Path, "chmod"),
                self.assertRaisesRegex(ValueError, "Verification failed"),
            ):
                import_snapshot.copy(source, ["orders"], output)
            self.assertFalse(output.exists())
            self.assertIn(
                "1006 rows", invoke("orders", "duplicates", "empty", "composite", "--output", output, ok=True)
            )
            self.assertEqual(os.stat(output).st_mode & 0o777, 0o600)
            original = output.read_bytes()
            invoke("orders", "--output", output)
            self.assertEqual(original, output.read_bytes())
            self.assertEqual(before, source.read_bytes())


if __name__ == "__main__":
    unittest.main()
