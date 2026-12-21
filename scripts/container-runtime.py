"""Print the harness provider for shell entry points."""
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "harness"))
from pgarbor_harness.config import container_runtime

try:
    print(container_runtime())
except RuntimeError as error:
    sys.exit(str(error))
