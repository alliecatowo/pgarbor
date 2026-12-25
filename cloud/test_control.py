import json
import os
import subprocess
import tempfile
import unittest

from billing import PLANS, scenario, verify_prices
from control import Workspace


class PreviewTest(unittest.TestCase):
    def test_preview(self):
        with tempfile.TemporaryDirectory() as root:
            now = 1000
            w = Workspace(root, clock=lambda: now)
            p = w.create()
            w.query(p, "CREATE TABLE trees(stock int); INSERT INTO trees VALUES (8)")
            branch = w.fork(p, "pr-42", 60)
            self.assertEqual(w.fork(p, "pr-42", 60), branch)
            w.query(p, "UPDATE trees SET stock=18", branch)
            self.assertEqual(w.query(p, "SELECT * FROM trees")[0]["rows"], [[8]])
            file = w.export(p, branch)
            other = w.create()
            with self.assertRaises(KeyError):
                w.query(other, "SELECT 1", branch)
            with self.assertRaises(ValueError):
                w.create()
            now += 61
            with self.assertRaises(KeyError):
                w.query(p, "SELECT 1", branch)
            self.assertEqual(w.expire(), 1)
            self.assertEqual(w.expire(), 0)
            w.close()
            response = subprocess.check_output([os.getenv("PGARBOR_BIN","pgarbor"),"--json","exec",file,
                                                "-c","SELECT * FROM trees"])
            self.assertEqual(json.loads(response)["statements"][0]["rows"], [[18]])

    def test_prices(self):
        for plan, p in PLANS.items():
            rows = [dict(id=term, product=p["product"], unit_amount=p[term], currency="usd", active=True,
                         livemode=False, lookup_key=p["product"]+"_"+term,
                         recurring=dict(interval=term, interval_count=1, usage_type="licensed"))
                    for term in ["month","year"]]
            self.assertEqual(len(verify_prices(plan, rows)), 2)
            rows[0]["livemode"] = True
            with self.assertRaises(ValueError):
                verify_prices(plan, rows)
            self.assertLess(scenario(plan,"month",2)["margin"], scenario(plan,"month")["margin"])
