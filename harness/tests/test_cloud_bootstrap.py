"""Synthetic tests for interrupted cloud bootstrap clones; never contact GitHub."""
from __future__ import annotations

import os
from pathlib import Path
import shutil
import subprocess


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "cloud-bootstrap.sh"


def setup_fixture(tmp_path: Path) -> tuple[Path, Path, dict[str, str]]:
    fixture = tmp_path / "fixture"
    (fixture / "scripts").mkdir(parents=True)
    (fixture / "scripts" / "cloud-setup.sh").write_text(
        'printf "ran" > "$BOOTSTRAP_MARKER"\n'
    )
    (fixture / "rust-toolchain.toml").write_text("[toolchain]\nchannel = 'test'\n")

    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    mock_git = bin_dir / "git"
    mock_git.write_text(
        "#!/bin/bash\n"
        "set -eu\n"
        'printf "%s\\n" "$*" >> "$MOCK_GIT_LOG"\n'
        'if [[ "${1:-}" == clone ]]; then\n'
        '  dest="${@: -1}"\n'
        '  mkdir -p "$dest"\n'
        '  if [[ "${MOCK_CLONE_MODE:-ok}" == fail ]]; then printf partial > "$dest/partial"; exit 17; fi\n'
        '  cp -R "$MOCK_FIXTURE"/. "$dest"/\n'
        '  exit 0\n'
        'fi\n'
        'if [[ "$2" == --show-prefix ]]; then exit 0; fi\n'
        'if [[ "$2" != --show-prefix && "${MOCK_MISSING_HEAD:-}" == yes ]]; then exit 1; fi\n'
        'if [[ "${1:-}" == rev-parse ]]; then printf "abc123\\n"; exit 0; fi\n'
        'exit 70\n'
    )
    mock_git.chmod(0o755)
    mock_mv = bin_dir / "mv"
    mock_mv.write_text(
        "#!/bin/bash\n"
        "set -eu\n"
        'target="${@: -1}"\n'
        'if [[ "$target" != "$PGARBOR_REPO" ]]; then exec "$REAL_MV" "$@"; fi\n'
        'if [[ "${MOCK_PUBLISH_RACE:-}" == directory ]]; then\n'
        '  mkdir -p "$target"\n'
        '  printf "user data" > "$target/keep.txt"\n'
        'elif [[ "${MOCK_PUBLISH_RACE:-}" == symlink ]]; then\n'
        '  ln -s "$target-missing" "$target"\n'
        'fi\n'
        'exec "$REAL_MV" "$@"\n'
    )
    mock_mv.chmod(0o755)
    marker = tmp_path / "setup-ran"
    log = tmp_path / "git.log"
    env = dict(os.environ)
    env.update({
        "PGARBOR_REPO": str(tmp_path / "checkout"),
        "MOCK_FIXTURE": str(fixture),
        "MOCK_GIT_LOG": str(log),
        "BOOTSTRAP_MARKER": str(marker),
        "REAL_MV": shutil.which("mv") or "/bin/mv",
        "PATH": str(bin_dir) + os.pathsep + env["PATH"],
    })
    return tmp_path / "checkout", log, env


def invoke(env: dict[str, str], cwd: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(["bash", str(SCRIPT)], cwd=cwd, env=env,
                          text=True, capture_output=True, check=False)


def test_failed_clone_is_cleaned_and_retry_uses_a_complete_staged_checkout(tmp_path: Path):
    repo, log, env = setup_fixture(tmp_path)
    precious = tmp_path / "keep.txt"
    precious.write_text("user data")
    env["MOCK_CLONE_MODE"] = "fail"

    first = invoke(env, tmp_path)
    assert first.returncode != 0
    assert "clone failed" in first.stderr
    assert not repo.exists()
    assert precious.read_text() == "user data"
    assert not list(tmp_path.glob(".pgarbor-bootstrap.*"))

    env["MOCK_CLONE_MODE"] = "ok"
    second = invoke(env, tmp_path)
    assert second.returncode == 0, second.stderr
    assert "abc123" in second.stdout
    assert (repo / "scripts" / "cloud-setup.sh").is_file()
    assert (repo / "rust-toolchain.toml").is_file()
    assert not (repo / ".pgarbor-bootstrap-id").exists()
    assert env.get("BOOTSTRAP_MARKER") and Path(env["BOOTSTRAP_MARKER"]).read_text() == "ran"
    assert len([line for line in log.read_text().splitlines() if line.startswith("clone ")]) == 2
    assert precious.read_text() == "user data"
    assert not list(tmp_path.glob(".pgarbor-bootstrap.*"))


def test_existing_partial_target_is_refused_without_touching_user_files(tmp_path: Path):
    repo, log, env = setup_fixture(tmp_path)
    repo.mkdir()
    sentinel = repo / "notes.txt"
    sentinel.write_text("keep me")

    result = invoke(env, tmp_path)

    assert result.returncode != 0
    assert "exists but is incomplete" in result.stderr
    assert "preserving all files" in result.stderr
    assert sentinel.read_text() == "keep me"
    assert not log.exists()
    assert not Path(env["BOOTSTRAP_MARKER"]).exists()


def test_existing_valid_checkout_runs_setup_without_cloning(tmp_path: Path):
    repo, log, env = setup_fixture(tmp_path)
    shutil.copytree(tmp_path / "fixture", repo)

    result = invoke(env, tmp_path)

    assert result.returncode == 0, result.stderr
    assert "abc123" in result.stdout
    assert Path(env["BOOTSTRAP_MARKER"]).read_text() == "ran"
    assert not any(line.startswith("clone ") for line in log.read_text().splitlines())


def test_dangling_symlink_target_is_preserved(tmp_path: Path):
    repo, log, env = setup_fixture(tmp_path)
    repo.symlink_to(tmp_path / "missing-target")

    result = invoke(env, tmp_path)

    assert result.returncode != 0
    assert "already exists" in result.stderr
    assert repo.is_symlink()
    assert repo.readlink() == tmp_path / "missing-target"
    assert not log.exists()


def test_target_created_at_publish_is_not_used_or_modified(tmp_path: Path):
    repo, log, env = setup_fixture(tmp_path)
    env["MOCK_PUBLISH_RACE"] = "directory"

    result = invoke(env, tmp_path)

    assert result.returncode != 0
    assert "appeared during clone" in result.stderr
    assert (repo / "keep.txt").read_text() == "user data"
    assert not (repo / "scripts" / "cloud-setup.sh").exists()
    assert not (repo / "checkout").exists()
    assert not Path(env["BOOTSTRAP_MARKER"]).exists()
    assert len([line for line in log.read_text().splitlines() if line.startswith("clone ")]) == 1


def test_symlink_created_at_publish_is_not_replaced_or_followed(tmp_path: Path):
    repo, _, env = setup_fixture(tmp_path)
    env["MOCK_PUBLISH_RACE"] = "symlink"

    result = invoke(env, tmp_path)

    assert result.returncode != 0
    assert "appeared during clone" in result.stderr
    assert repo.is_symlink()
    assert repo.readlink() == Path(str(repo) + "-missing")
    assert not Path(env["BOOTSTRAP_MARKER"]).exists()

def test_checkout_without_head_never_runs_setup(tmp_path):
    repo, _, env = setup_fixture(tmp_path)
    shutil.copytree(env["MOCK_FIXTURE"], repo)
    env["MOCK_MISSING_HEAD"] = "yes"
    result = invoke(env, tmp_path)
    assert result.returncode != 0
    assert "complete checkout" in result.stderr
    assert not Path(env["BOOTSTRAP_MARKER"]).exists()

def test_invalid_staged_head_can_be_retried(tmp_path):
    repo, _, env = setup_fixture(tmp_path)
    env["MOCK_MISSING_HEAD"] = "yes"
    assert invoke(env, tmp_path).returncode != 0
    assert not repo.exists()
    del env["MOCK_MISSING_HEAD"]
    assert invoke(env, tmp_path).returncode == 0
