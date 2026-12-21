import os
import subprocess
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import shutil

SCRIPT = Path(__file__).resolve().parents[2] / 'scripts/worker.sh'


def test_clean_workers(tmp_path):
    def run(n):
        tree = tmp_path / str(n)
        (tree / "scripts").mkdir(parents=True)
        shutil.copy(SCRIPT, tree / "scripts")
        env = dict(HOME=str(tree), PATH="/usr/bin:/bin", XDG_CACHE_HOME="/unwritable",
                   TMPDIR="/unwritable", PGARBOR_CONTAINER_RUNTIME="absent-provider")
        def command(*args, check=True):
            return subprocess.run(args, cwd=tree, env=env, capture_output=True,
                                  text=True, check=check)
        command("git","init")
        command("git","-c","user.name=Test","-c","user.email=test@example.org",
                "commit","--allow-empty","-m","worker")
        command("git","config","core.excludesfile","/missing/user/ignore")
        (tree/".git/paperclip-ignore").write_text("ignored.tmp\n")
        (tree/"ignored.tmp").touch()
        start = ["bash","scripts/worker.sh"]
        command(*start,"git","check-ignore","ignored.tmp")
        result = command(*start,"sh","-c",'test -w "$TMPDIR" && test -w "$XDG_CACHE_HOME" && echo "$CARGO_TARGET_DIR"')
        assert result.stdout.strip() == str(tree.resolve()/"target")
        assert command(*start,"false",check=False).returncode != 0
        assert command(*start,"true").returncode == 0
        return result.stdout
    with ThreadPoolExecutor(2) as pool:
        assert len(set(pool.map(run, range(2)))) == 2
