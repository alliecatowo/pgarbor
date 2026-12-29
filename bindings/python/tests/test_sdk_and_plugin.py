import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "bindings" / "python"))


def test_exec_params_snapshots_diff_reset_undo_compact(tmp_path):
    import pgarbor

    with pgarbor.connect(str(tmp_path / "sdk.pga")) as conn:
        cur = conn.execute("SELECT $1::int + 1 AS v, $2::text AS t, $3::bool AS b", [41, None, True])
        assert [d[0] for d in cur.description] == ["v", "t", "b"]
        assert cur.fetchall() == [("42", None, "t")]
        assert conn.execute("SELECT 7 AS seven", []).fetchone() == ("7",)

        conn.execute("CREATE TABLE items(id int primary key)")
        conn.create_snapshot("main", "v1")
        conn.create_branch_from_snapshot("from-snap", "main", "v1")

        directory = conn.branch_directory()
        main_entry = next(e for e in directory if e["name"] == "main")
        assert any(s["label"] == "v1" for s in main_entry["snapshots"])
        assert any(e["name"] == "from-snap" and e["from"] == "main" for e in directory)

        conn.create_branch("feat", "main")
        feat = conn._open_branch_session("feat")
        try:
            feat.execute("CREATE TABLE feat_only(x int)")
        finally:
            feat.close()

        diff = conn.diff_branch("feat", "main")
        assert diff["branch"] == "feat"
        assert diff["against"] == "main"
        assert "+ table public.feat_only" in diff["rendered"]
        assert any(c["kind"] == "added" and c["name"] == "public.feat_only" for c in diff["schema"])

        conn.undo_branch("feat", to="main", undo_backup="feat-bak")
        assert conn.diff_branch("feat", "main")["schema"] == []
        assert "feat-bak" in conn.branches()

        conn.reset_branch("feat", "feat-bak")
        assert any(c["name"] == "public.feat_only" for c in conn.diff_branch("feat", "main")["schema"])

        conn.compact()


def test_ephemeral_branch_cleanup_and_keep(tmp_path):
    import pgarbor

    with pgarbor.connect(str(tmp_path / "eph.pga")) as conn:
        conn.execute("CREATE TABLE t(id int primary key)")
        seen = ""
        with pytest.raises(RuntimeError, match="boom"):
            with conn.ephemeral_branch() as br:
                seen = br.name
                assert seen in conn.branches()
                br.execute("INSERT INTO t VALUES (1)")
                br.execute("CREATE TABLE temp_only(x int)")
                assert any(c["name"] == "public.temp_only" for c in br.diff("main")["schema"])
                raise RuntimeError("boom")
        assert seen not in conn.branches()
        assert conn.execute("SELECT count(*) FROM t").fetchone() == ("0",)

        with conn.ephemeral_branch(from_branch="main") as kept:
            kept_name = kept.keep()
        assert kept_name in conn.branches()
        conn.delete_branch(kept_name)


def test_branch_url_wave_30():
    import pgarbor

    assert (
        pgarbor.branch_url("postgres://postgres@127.0.0.1:5432/postgres?sslmode=disable", "feat/login")
        == "postgres://postgres@127.0.0.1:5432/postgres%40feat%2Flogin?sslmode=disable"
    )
    assert (
        pgarbor.branch_url("postgres://postgres@127.0.0.1:5432/app%40old?sslmode=disable", "next")
        == "postgres://postgres@127.0.0.1:5432/app%40next?sslmode=disable"
    )
    assert (
        pgarbor.branch_url("postgres://postgres@127.0.0.1:5432/postgres?sslmode=disable", "feat/1", mode="options")
        == "postgres://postgres@127.0.0.1:5432/postgres?sslmode=disable&options=-c%20pgarbor.branch%3Dfeat%2F1"
    )
    with pytest.raises(ValueError) as exc_info:
        pgarbor.branch_url("postgres:supersecret@localhost/db", "feat")
    assert "supersecret" not in str(exc_info.value)


def test_pytest_plugin_fixtures(pgarbor_branch, pgarbor_dsn):
    from urllib.parse import unquote

    assert pgarbor_branch.branch.startswith("ephemeral-")
    assert pgarbor_branch.execute("SELECT 1").fetchone() == ("1",)
    assert f"postgres%40{pgarbor_branch.branch}" in pgarbor_dsn or f"@{pgarbor_branch.branch}" in unquote(pgarbor_dsn)


@pytest.fixture(scope="module")
def custom_seed_db(tmp_path_factory):
    import pgarbor

    path = tmp_path_factory.mktemp("custom") / "seed.pga"
    with pgarbor.connect(str(path)) as conn:
        conn.execute("CREATE TABLE seeded(v text)")
        conn.execute("INSERT INTO seeded VALUES ('ok')")
    return path


from pgarbor.pytest_plugin import make_ephemeral_branch_fixture  # noqa: E402

custom_branch = make_ephemeral_branch_fixture("custom_seed_db", from_branch="main", scope="function")


def test_make_ephemeral_branch_fixture(custom_branch):
    assert custom_branch.execute("SELECT v FROM seeded").fetchone() == ("ok",)
    custom_branch.execute("INSERT INTO seeded VALUES ('isolated')")
    assert custom_branch.execute("SELECT count(*) FROM seeded").fetchone() == ("2",)
