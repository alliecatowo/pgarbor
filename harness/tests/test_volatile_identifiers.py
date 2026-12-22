"""Per-run identifiers in message text are masked; everything else still differs."""

import importlib

import pytest

from pgarbor_harness import config
from pgarbor_harness.compare.normalize import _redact_volatile


@pytest.mark.parametrize("reference, target", [
    ("permission denied for database pgarbor_case_12_0123456789",
     "permission denied for database postgres"),
    ('SQL statement "ALTER DATABASE pgarbor_case_12_0123456789 SET x = 1"',
     'SQL statement "ALTER DATABASE postgres SET x = 1"'),
    ('finished analyzing table "pgarbor_case_12_0123456789.public.t"',
     'finished analyzing table "postgres.public.t"'),
    ("permission denied for schema pg_temp_26", "permission denied for schema pg_temp_3"),
    ("Process 5 waits for ShareLock on transaction 15; blocked by process 6.",
     "Process 9 waits for ShareLock on transaction 71; blocked by process 8."),
    ("Key (oprname, oprleft, oprright, oprnamespace)=(===, 20, 20, 49155) already exists.",
     "Key (oprname, oprleft, oprright, oprnamespace)=(===, 20, 20, 16400) already exists."),
])
def test_volatile_parts_compare_equal(reference: str, target: str) -> None:
    assert _redact_volatile(reference) == _redact_volatile(target)
    assert _redact_volatile(_redact_volatile(reference)) == _redact_volatile(reference)


@pytest.mark.parametrize("text", [
    "Key (id)=(49155) already exists.",
    "Key (oprname, oprleft, oprright, oprnamespace)=(===, 20, 20, 2200) already exists.",
    'database "other" does not exist',
    'relation "postgres" does not exist',
    "Process 5 is still waiting",
])
def test_other_text_is_unchanged(text: str) -> None:
    assert _redact_volatile(text) == text


def test_private_oracle_is_selected_by_environment(monkeypatch: pytest.MonkeyPatch) -> None:
    default = (config.HARNESS_CONTAINER_NAME, config.HARNESS_CONTAINER_PORT)
    with monkeypatch.context() as env:
        env.setenv("PGARBOR_ORACLE_CONTAINER", "private-oracle")
        env.setenv("PGARBOR_ORACLE_PORT", "1234")
        importlib.reload(config)
        assert (config.HARNESS_CONTAINER_NAME, config.HARNESS_CONTAINER_PORT) == ("private-oracle", 1234)
    importlib.reload(config)
    assert (config.HARNESS_CONTAINER_NAME, config.HARNESS_CONTAINER_PORT) == default
