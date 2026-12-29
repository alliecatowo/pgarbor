import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
if str(ROOT / "bindings" / "python") not in sys.path:
    sys.path.insert(0, str(ROOT / "bindings" / "python"))

# Expose plugin fixtures directly so both installed `pytest11` runs and `--no-project` CI runs pass.
from pgarbor.pytest_plugin import pgarbor_branch, pgarbor_db, pgarbor_dsn  # noqa: E402, F401
