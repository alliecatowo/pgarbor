"""Shared pytest configuration.

* Adds ``harness/`` to sys.path so ``import pgarbor_harness`` works without installation.
* Tests marked ``@pytest.mark.oracle`` need the pinned PG18 container (podman) and are
  skipped unless ``PGARBOR_ORACLE=1``.
"""

import os
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))


def pytest_collection_modifyitems(config, items):
    if os.environ.get("PGARBOR_ORACLE") == "1":
        return
    skip = pytest.mark.skip(reason="needs the PG18 oracle container (set PGARBOR_ORACLE=1)")
    for item in items:
        if "oracle" in item.keywords:
            item.add_marker(skip)


@pytest.fixture(autouse=True)
def _no_tsearch_mounts(request, monkeypatch):
    """Lifecycle tests fake the container; its default spec mounts no tsearch files for them.
    ``tests/test_tsearch_mounts.py`` and the real-oracle tests keep the real default."""
    if request.path.name == "test_tsearch_mounts.py" or "oracle" in request.keywords:
        return
    from pgarbor_harness.oracle import container

    monkeypatch.setattr(container, "tsearch_mounts", lambda: ())
