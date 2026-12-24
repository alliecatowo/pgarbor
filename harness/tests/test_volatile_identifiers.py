"""Per-run identifiers in message text are masked; everything else still differs."""

import importlib

import pytest

from pgarbor_harness import config
from pgarbor_harness.compare.normalize import _redact_volatile, _volatile_identifiers
from pgarbor_harness.model import ErrorInfo, StatementResult, StepObservation, Transcript


@pytest.mark.parametrize("reference, target", [
    ("permission denied for database pgarbor_case_12_0123456789",
     "permission denied for database postgres"),
    ('SQL statement "ALTER DATABASE pgarbor_case_12_0123456789 SET x = 1"',
     'SQL statement "ALTER DATABASE postgres SET x = 1"'),
    ('finished analyzing table "pgarbor_case_12_0123456789.public.t"',
     'finished analyzing table "postgres.public.t"'),
    ("permission denied for schema pg_temp_26", "permission denied for schema pg_temp_3"),
    ('schema "pg_toast_temp_26" does not exist', 'schema "pg_toast_temp_3" does not exist'),
    ("drop cascades to function pg_temp_26.f()", "drop cascades to function pg_temp_3.f()"),
    ("Process 5 waits for ShareLock on transaction 15; blocked by process 6.",
     "Process 9 waits for ShareLock on transaction 71; blocked by process 8."),
])
def test_volatile_parts_compare_equal(reference: str, target: str) -> None:
    assert _redact_volatile(reference) == _redact_volatile(target)
    assert _redact_volatile(_redact_volatile(reference)) == _redact_volatile(reference)


def test_verbose_report_measurements_are_masked() -> None:
    report = ('finished {} "postgres.public.t"{}\n'
              "tuples: 10 live\navg read rate: {} MB/s, avg write rate: {} MB/s\n"
              "buffer usage: {} hits, 0 reads, {} dirtied\nWAL usage: {} records\n"
              "system usage: CPU: user: 0.00 s, system: 0.00 s, elapsed: {} s")
    for verb, tail in (("analyzing table", ""), ("vacuuming", ": index scans: 0")):
        quiet = report.format(verb, tail, "0.000", "0.000", 200, 0, 5, "0.00")
        busy = report.format(verb, tail, "0.000", "7.812", 203, 1, 3, "0.01")
        assert _redact_volatile(quiet) == _redact_volatile(busy)
        assert "tuples: 10 live" in _redact_volatile(busy)


@pytest.mark.parametrize("text", [
    "buffer usage: 200 hits",
    "Key (id)=(49155) already exists.",
    'database "other" does not exist',
    'relation "postgres" does not exist',
    "Process 5 is still waiting",
    'invalid input syntax for type integer: "pg_temp_1"',
    'relation "pg_temp_1" does not exist',
    "Key (name)=(pg_temp_1) already exists.",
])
def test_other_text_is_unchanged(text: str) -> None:
    assert _redact_volatile(text) == text


def _duplicate_key_detail(detail: str, schema: str, constraint: str) -> str:
    error = ErrorInfo(severity="ERROR", sqlstate="23505", message="duplicate key", detail=detail,
                      schema_name=schema, constraint_name=constraint)
    step = StepObservation(index=0, session="a", kind="sql", results=[StatementResult(kind="error", error=error)])
    _volatile_identifiers(Transcript(case_id="c", endpoint="target", steps=[step]))
    return error.detail


def test_catalog_duplicate_key_keeps_builtin_oids() -> None:
    detail = "Key (oprname, oprleft, oprright, oprnamespace)=(===, 20, 20, {}) already exists."
    constraint = "pg_operator_oprname_l_r_n_index"
    for oid in ("49155", "16400"):
        assert _duplicate_key_detail(detail.format(oid), "pg_catalog", constraint) == \
            detail.format("<oid>")
    builtin = detail.format("2200")
    assert _duplicate_key_detail(builtin, "pg_catalog", constraint) == builtin


@pytest.mark.parametrize("constraint, columns, values, masked", [
    ("pg_amop_opr_fam_index", "amopopr, amoppurpose, amopfamily",
     "486078, s, 486079", "<oid>, s, <oid>"),
    ("pg_amop_opr_fam_index", "amopopr, amoppurpose, amopfamily",
     "97, s, 486079", "97, s, <oid>"),
    ("pg_amop_fam_strat_index", "amopfamily, amoplefttype, amoprighttype, amopstrategy",
     "486079, 486070, 23, 1", "<oid>, <oid>, 23, 1"),
    ("pg_operator_oprname_l_r_n_index", "oprname, oprleft, oprright, oprnamespace",
     "===, 486070, 486070, 2200", "===, <oid>, <oid>, 2200"),
])
def test_catalog_duplicate_key_masks_every_user_oid(
        constraint: str, columns: str, values: str, masked: str) -> None:
    detail = f"Key ({columns})=({values}) already exists."
    assert _duplicate_key_detail(detail, "pg_catalog", constraint) == \
        f"Key ({columns})=({masked}) already exists."


@pytest.mark.parametrize("detail, schema, constraint", [
    ("Key (mapcfg)=(20000) already exists.", "public", "t_mapcfg_key"),
    ("Key (mapcfg)=(20000) already exists.", "public", "pg_ts_config_map_index"),
    ("Key (mapcfg, maptokentype, mapseqno)=(\u00b2, 1, 1) already exists.",
     "pg_catalog", "pg_ts_config_map_index"),
])
def test_other_duplicate_keys_are_unchanged(detail: str, schema: str, constraint: str) -> None:
    assert _duplicate_key_detail(detail, schema, constraint) == detail


def test_private_oracle_is_selected_by_environment(monkeypatch: pytest.MonkeyPatch) -> None:
    default = (config.HARNESS_CONTAINER_NAME, config.HARNESS_CONTAINER_PORT)
    with monkeypatch.context() as env:
        env.setenv("PGARBOR_ORACLE_CONTAINER", "private-oracle")
        env.setenv("PGARBOR_ORACLE_PORT", "1234")
        importlib.reload(config)
        assert (config.HARNESS_CONTAINER_NAME, config.HARNESS_CONTAINER_PORT) == ("private-oracle", 1234)
    importlib.reload(config)
    assert (config.HARNESS_CONTAINER_NAME, config.HARNESS_CONTAINER_PORT) == default
