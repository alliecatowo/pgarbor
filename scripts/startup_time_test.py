"""Unit tests for scripts/startup_time.py: run with `python3 -I scripts/startup_time_test.py`."""
import importlib.util
import os
import unittest

_spec = importlib.util.spec_from_file_location("startup_time", os.path.join(os.path.dirname(__file__), "startup_time.py"))
startup_time = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(startup_time)


class CompareTest(unittest.TestCase):
    def test_flags_only_the_measurements_beyond_the_limit(self):
        head = {"version_ms": 13.0, "one_statement_ms": 20.0}
        base = {"version_ms": 5.0, "one_statement_ms": 19.0}
        flags = startup_time.compare(head, base, factor=1.25, slack_ms=5.0)
        self.assertEqual(len(flags), 1, flags)
        self.assertTrue(flags[0].startswith("version_ms: 13.0 ms against 5.0 ms"))

    def test_equal_numbers_are_not_flagged(self):
        numbers = {"version_ms": 3.0, "one_statement_ms": 7.0}
        self.assertEqual(startup_time.compare(numbers, numbers, factor=1.25, slack_ms=5.0), [])

    def test_slack_keeps_tiny_differences_quiet(self):
        self.assertEqual(startup_time.compare({"version_ms": 4.0}, {"version_ms": 0.5}, 1.25, 5.0), [])


if __name__ == "__main__":
    unittest.main()
