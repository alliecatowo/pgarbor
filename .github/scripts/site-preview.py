# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
# https://polyformproject.org/licenses/small-business/1.0.0
"""Deploy approved site artifacts to the dedicated preview project and retire stale revisions."""
import json
import os
from pathlib import Path
import subprocess
from urllib.parse import urlencode
from urllib.request import Request, urlopen

from preview_guard import PROJECT, matches, preview

env = os.environ
# Keep deletion credentials out of the deploy CLI and GitHub subprocesses.
retire_token = env.pop("VERCEL_PREVIEW_RETIRE_TOKEN", None)
number = int(env["PR"])
project = env["VERCEL_PROJECT_ID"]
team = env["VERCEL_ORG_ID"]
if project != PROJECT:
    raise RuntimeError("Unexpected preview project")


def live():
    return json.loads(subprocess.check_output(
        ["gh", "api", f"repos/{env['GITHUB_REPOSITORY']}/pulls/{number}"]))


def api(route, method="GET", **params):
    url = "https://api.vercel.com/" + route + "?" + urlencode(dict(teamId=team, **params))
    token = retire_token if method == "DELETE" else env["VERCEL_TOKEN"]
    req = Request(url, method=method, headers={"Authorization": "Bearer " + token})
    with urlopen(req, timeout=30) as response:
        return json.loads(response.read() or b"{}")


def previous():
    params = dict(projectId=project, limit=100)
    while True:
        page = api("v6/deployments", **params)
        for item in page["deployments"]:
            if preview(item) and item["meta"]["pgarborPR"] == str(number):
                yield item["uid"], item["meta"]["revision"]
        cursor = page.get("pagination", {}).get("next")
        if not cursor:
            break
        params["until"] = cursor


def publish():
    root = Path(env["RUNNER_TEMP"]) / "preview"
    # The GitHub job never builds PR code. Only the isolated preview project builds Next.
    source = (root / "app/page.tsx").is_file()
    extensions = {".js", ".css", ".html", ".png", ".svg", ".woff2", ".wasm", ".txt"}
    if source:
        extensions |= {".tsx", ".ts", ".json", ".yaml", ".md", ".mjs"}
    inputs = {"package.json", "pnpm-lock.yaml", "pnpm-workspace.yaml", "tsconfig.json", "next.config.ts"}
    for path in root.rglob("*"):
        rel = path.relative_to(root)
        if path.is_symlink() or any(p.startswith(".") for p in rel.parts):
            raise ValueError("Invalid preview path")
        if (source and str(rel) not in inputs | {"docs.json", "instrumentation.ts", "worker", "worker/package.json"}
                and rel.parts[0] not in {"app", "components", "lib", "public"}):
            raise ValueError("Unexpected application input")
        if path.is_file() and path.suffix not in extensions:
            raise ValueError("Unexpected preview file")
    if source:
        if not all((root / name).is_file() for name in inputs):
            raise ValueError("Incomplete Next.js source")
        work = root
        (work / "vercel.json").write_text(json.dumps({
            "framework": "nextjs",
            "build": {"env": {"PGARBOR_SURFACE": "site"}},
            "env": {"PGARBOR_SURFACE": "site"},
        }))
        # Send the pre-split assets separately. The isolated Vercel build
        # restores them. Never execute the artifact in this credentialed job.
        flags = []
    else:
        if not (root / "index.html").is_file():
            raise ValueError("Missing preview entry point")
        work = root.parent / "upload"
        out = work / ".vercel/output"
        out.mkdir(parents=True)
        (out / "config.json").write_text(json.dumps({"version": 3}))
        root.rename(out / "static")
        flags = ["--prebuilt"]
    result = subprocess.check_output([
        "vercel", "deploy", *flags, "--environment", "preview", "--yes", "--project", project,
        "--meta", f"pgarborPR={number}", "--meta", "revision=" + env["HEAD_REV"], "--json"
    ], cwd=work, text=True)
    data = json.loads(result)
    return data.get("deployment", data)


pr = live()
expected = pr
if pr["state"] == "closed":
    obsolete = list(previous())
elif (pr["head"]["sha"] == env["HEAD_REV"] and pr["head"]["repo"]["full_name"] == env["GITHUB_REPOSITORY"]
      and pr["user"]["login"] == env["GITHUB_REPOSITORY_OWNER"] and pr["base"]["ref"] == "main"):
    obsolete = list(previous())
    deployment = publish()
    latest = live()
    expected = latest
    if latest["state"] == "closed":
        obsolete.append((deployment["id"], env["HEAD_REV"]))
    elif latest["head"]["sha"] != env["HEAD_REV"]:
        # Keep the last usable preview until a newer build actually succeeds.
        obsolete = [(deployment["id"], env["HEAD_REV"])]
    else:
        url = deployment["url"]
        if not url.startswith("https://"):
            url = "https://" + url
        with open(env["GITHUB_OUTPUT"], "a") as outputs:
            print("url=" + url, file=outputs)
        with open(env["GITHUB_STEP_SUMMARY"], "a") as summary:
            print(f"[Preview PR #{number}]({url})", file=summary)
else:
    obsolete = []

def report(message, warning=False):
    if warning:
        print("::warning title=Preview cleanup deferred::" + message)
    with open(env["GITHUB_STEP_SUMMARY"], "a") as summary:
        print("\n### Preview retirement\n\n" + message, file=summary)


pending = set(obsolete)
if not pending:
    report(f"No obsolete previews found for PR #{number}.")
elif not retire_token:
    report(f"{len(pending)} preview(s) for PR #{number} remain pending. "
           "Immediate cleanup needs VERCEL_PREVIEW_RETIRE_TOKEN in the site-preview environment. "
           "Vercel retention exceptions apply. Run `mise run preview-cleanup` for a private inventory.", True)
else:
    retired = 0
    for uid, revision in sorted(pending):
        route = "v13/deployments/" + uid
        if not matches(api(route), uid, number, revision):
            raise RuntimeError("Preview identity changed. Refusing deletion.")
        now = live()
        if (now["state"], now["head"]["sha"], now["updated_at"]) != (
                expected["state"], expected["head"]["sha"], expected["updated_at"]):
            report(f"PR #{number} changed. Recheck {len(pending) - retired} remaining preview(s).", True)
            break
        result = api(route, method="DELETE")
        if result.get("state") != "DELETED" or result.get("uid") != uid:
            raise RuntimeError("Vercel did not confirm preview deletion")
        retired += 1
    else:
        report(f"Retired {retired} obsolete preview(s) for PR #{number}.")
