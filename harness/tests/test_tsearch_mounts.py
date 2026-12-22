"""The oracle mounts the repository's ispell files, and checks their content both sides."""

from __future__ import annotations

import subprocess
from pathlib import Path

import pytest

from pgarbor_harness import config
from pgarbor_harness.oracle import container as oc

PATHS = [f"{oc.TSEARCH_DIR}/{name}" for name in oc.TSEARCH_FILES]


def test_default_container_mounts_the_repository_files_read_only() -> None:
    mounts = oc.OracleContainer().spec.mounts
    assert [cont for _host, cont, _opts in mounts] == PATHS
    for host, cont, opts in mounts:
        assert Path(host) == config.paths().root.resolve() / oc.TSEARCH_REPO_DIR / Path(cont).name
        assert opts == "ro,Z"


def test_a_changed_repository_file_is_refused(tmp_path: Path) -> None:
    data = tmp_path / oc.TSEARCH_REPO_DIR
    data.mkdir(parents=True)
    with pytest.raises(oc.OracleError, match="cannot read"):
        oc.tsearch_mounts(tmp_path)
    for name in oc.TSEARCH_FILES:
        (data / name).write_text("changed")
    with pytest.raises(oc.OracleError, match="sha256"):
        oc.tsearch_mounts(tmp_path)


@pytest.mark.parametrize("stale", [False, True])
def test_the_files_the_server_sees_are_checked(monkeypatch, stale: bool) -> None:
    monkeypatch.setattr(oc, "runtime", lambda: "docker")
    lines = "".join(f"{'0' * 64 if stale else sha}  {oc.TSEARCH_DIR}/{name}\n"
                    for name, sha in oc.TSEARCH_FILES.items())
    calls: list[list[str]] = []

    def runner(argv, input_text=None):
        calls.append(list(argv))
        return subprocess.CompletedProcess(argv, 0, lines, "")

    container = oc.OracleContainer(runner=runner)
    if stale:
        with pytest.raises(oc.OracleError, match="recreate the container"):
            container.verify_tsearch_files()
    else:
        container.verify_tsearch_files()
    assert calls == [["docker", "exec", config.HARNESS_CONTAINER_NAME, "sha256sum", *PATHS]]
