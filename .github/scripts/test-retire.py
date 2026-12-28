# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
from contextlib import redirect_stdout
from io import StringIO
import json
import os
from pathlib import Path
import runpy
from tempfile import TemporaryDirectory
from unittest.mock import patch, MagicMock

module = runpy.run_path(str(Path(__file__).with_name("retire-previews.py")))
first = {"uid": "dpl_A", "target": None, "name":"pgarbor-previews", "created":1,
         "projectId":module["PROJECT"], "meta":{"pgarborPR":"246","revision":"a"*40}}
second = dict(first, uid="dpl_B", created=2, readyState="READY",
              meta={"pgarborPR":"246","revision":"b"*40})
excluded = [dict(first,target="production"), dict(first,projectId="wrong"), dict(first,meta={})]


def select(state, sha="b"):
    return [row for row, snapshot in module["candidates"]([first,second,*excluded],
                lambda n: {"state":state, "head":{"sha":sha*40}})]


assert select("closed") == [first,second]
assert select("open") == [first]
assert select("open","c") == []
second["readyState"] = "ERROR"
assert select("open") == []


def closure(token="", changed=False, current=None, result=None, items=None):
    """Run the trusted close job offline, including credential selection and summary."""
    pr = {"state": "closed", "head": {"sha": "b"*40}, "updated_at": "today"}
    checks = iter([pr, dict(pr, state="open") if changed else pr])
    deleted = []

    def github(command):
        assert command[0] == "gh"
        assert "VERCEL_PREVIEW_RETIRE_TOKEN" not in os.environ
        return json.dumps(next(checks))

    def vercel(request, timeout):
        response = MagicMock()
        if request.get_method() == "DELETE":
            assert token and request.headers["Authorization"] == "Bearer " + token
            assert request.selector.split("?")[0] == "/v13/deployments/dpl_A"
            deleted.append("dpl_A")
            data = result if result is not None else {"state": "DELETED", "uid": "dpl_A"}
        else:
            assert request.headers["Authorization"] == "Bearer reader"
            if request.selector.startswith("/v6/"):
                data = {"deployments": items if items is not None else [first, *excluded]}
            else:
                data = current if current is not None else dict(first, id="dpl_A")
        response.__enter__.return_value.read.return_value = json.dumps(data).encode()
        return response

    with TemporaryDirectory() as directory:
        summary = Path(directory) / "summary"
        settings = dict(PR="246", VERCEL_PROJECT_ID=module["PROJECT"], VERCEL_ORG_ID="org",
                        GITHUB_REPOSITORY="alliecatowo/pgarbor", GITHUB_STEP_SUMMARY=str(summary),
                        VERCEL_TOKEN="reader", VERCEL_PREVIEW_RETIRE_TOKEN=token)
        output = StringIO()
        with (patch.dict(os.environ, settings, clear=True), redirect_stdout(output),
              patch("subprocess.check_output", github), patch("urllib.request.urlopen", vercel)):
            runpy.run_path(str(Path(__file__).with_name("site-preview.py")))
        return deleted, summary.read_text(), output.getvalue()


deleted, summary, log = closure()
assert not deleted and "remain pending" in summary and "::warning" in log
deleted, summary, log = closure("writer", changed=True)
assert not deleted and "changed" in summary and "::warning" in log
deleted, summary, log = closure("writer")
assert deleted == ["dpl_A"] and "Retired 1" in summary and not log
other = dict(first, meta={"pgarborPR": "247", "revision": "a"*40})
deleted, summary, log = closure("writer", items=[*excluded, other, dict(first, uid="../bad")])
assert not deleted and "No obsolete" in summary and not log
for change in ({"id": "dpl_B"}, {"target": "production"}, {"projectId": "other"},
               {"meta": second["meta"]}, {"meta": other["meta"]}):
    try:
        closure("writer", current={**first, "id": "dpl_A", **change})
    except RuntimeError as error:
        assert "identity changed" in str(error)
    else:
        raise AssertionError("Accepted a changed deployment")
for receipt in ({}, {"state": "DELETED", "uid": "dpl_B"}):
    try:
        closure("writer", result=receipt)
    except RuntimeError as error:
        assert "did not confirm" in str(error)
    else:
        raise AssertionError("Accepted an invalid deletion receipt")
print("Preview selection, deferred cleanup, target checks and deletion receipts passed")

comment = runpy.run_path(str(Path(__file__).with_name("preview-comment.py")))
repo = "alliecatowo/pgarbor"
url = "https://pgarbor-previews-ab1-team.vercel.app"
pull = {"state": "open", "head": {"sha": "a"*40, "repo": {"full_name": repo}, "ref": "feature"},
        "base": {"ref": "main"}, "user": {"login": "alliecatowo"}}
bot = {"id": 23, "body": comment["MARK"], "user": {"login": "github-actions[bot]"}}
for closed, comments, method in [
    (False, [dict(bot, user={"login": "other"})], "POST"),
    (False, [bot], "PATCH"), (True, [bot], "PATCH"), (True, [], None)
]:
    call = MagicMock(side_effect=[dict(pull, state="closed" if closed else "open"), [comments], {}])
    with patch.dict(comment["update"].__globals__, gh=call):
        comment["update"](repo, 12, "a"*40, url)
    assert call.call_count == (3 if method else 2)
    if method:
        assert call.call_args.args[2] == method
        assert (url in call.call_args.args[-1]) != closed
call = MagicMock(return_value=pull)
with patch.dict(comment["update"].__globals__, gh=call):
    comment["update"](repo, 12, "b"*40, url)
assert call.call_count == 1
print("PR preview creation, update, stale heads and withdrawal passed")


def publish_source():
    """The trusted publisher uploads parts individually without running artifact code."""
    with TemporaryDirectory() as directory:
        root = Path(directory) / "preview"
        for name in ("app/page.tsx", "package.json", "pnpm-lock.yaml", "pnpm-workspace.yaml",
                     "tsconfig.json", "next.config.ts", "lib/site-assets.mjs",
                     "lib/packed-assets/manifest.json", "lib/packed-assets/0-0.txt"):
            file = root / name
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text("fixture")
        settings = dict(PR="246", HEAD_REV="a"*40, VERCEL_PROJECT_ID=module["PROJECT"],
                        VERCEL_ORG_ID="org", VERCEL_TOKEN="reader", RUNNER_TEMP=directory,
                        GITHUB_REPOSITORY=repo, GITHUB_REPOSITORY_OWNER="alliecatowo",
                        GITHUB_OUTPUT=directory+"/out", GITHUB_STEP_SUMMARY=directory+"/summary")

        def cli(command, **kwargs):
            if command[0] == "gh":
                return json.dumps(pull)
            assert command[:2] == ["vercel", "deploy"] and kwargs["cwd"] == root
            assert not any(arg.startswith("--archive") for arg in command)
            assert command[command.index("--project")+1] == module["PROJECT"]
            assert command[command.index("--environment")+1] == "preview"
            return json.dumps({"id": "dpl_A", "url": url})

        response = MagicMock()
        response.__enter__.return_value.read.return_value = b'{"deployments":[]}'
        with (patch.dict(os.environ, settings, clear=True),
              patch("subprocess.check_output", cli), patch("urllib.request.urlopen", return_value=response)):
            runpy.run_path(str(Path(__file__).with_name("site-preview.py")))
        assert Path(settings["GITHUB_OUTPUT"]).read_text().strip() == "url="+url


publish_source()
print("Isolated source publishing with individual asset uploads passed")
