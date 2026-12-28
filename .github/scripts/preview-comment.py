# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"""Keep a single protected preview link on the owning pull request."""
import json
import os
import re
import subprocess

MARK = "<!-- pgarbor-site-preview -->"


def gh(path, *args):
    return json.loads(subprocess.check_output(["gh", "api", path, *args], timeout=45))


def update(repo, number, revision, url):
    base = f"repos/{repo}"
    pr = gh(f"{base}/pulls/{number}")
    if pr["base"]["ref"] != "main" or pr["user"]["login"] != repo.split("/")[0]:
        return
    closed = pr["state"] == "closed"
    if not closed and (not url or pr["head"]["sha"] != revision or
                       (pr["head"].get("repo") or {}).get("full_name") != repo):
        return
    path = f"{base}/issues/{number}/comments"
    pages = gh(path + "?per_page=100", "--paginate", "--slurp")
    existing = next((c["id"] for page in pages for c in page
                     if c["user"]["login"] == "github-actions[bot]"
                     and (c["body"] or "").startswith(MARK)), None)
    if closed:
        if not existing:
            return
        message = "This PR is closed. Its preview link has been withdrawn."
    else:
        if not re.fullmatch(r"https://pgarbor-previews-[a-z0-9-]+\.vercel\.app/?", url):
            raise ValueError("Unexpected preview hostname")
        branch = pr["head"]["ref"].replace("`", "")
        message = (f"[Open protected preview]({url}) · `{branch}` · `{revision[:12]}`\n\n"
                   "Sign in to Vercel to view this revision. Production is unchanged.")
    body = MARK + "\n### PGArbor site preview\n\n" + message
    if existing:
        path = f"{base}/issues/comments/{int(existing)}"
    gh(path, "--method", "PATCH" if existing else "POST", "-f", "body=" + body)


if __name__ == "__main__":
    update(os.environ["GITHUB_REPOSITORY"], int(os.environ["PR"]),
           os.environ["HEAD_REV"], os.environ.get("PREVIEW_URL", ""))
