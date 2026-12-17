"""Run from repo root after the two pinned checkouts: python3 -B .github/approvabot/test_review.py"""

from copy import deepcopy
import base64
import json
from pathlib import Path
import socket
import unittest
from unittest.mock import patch

import review

BASE = "b" * 40
HEAD = "a" * 40
REPO = {"full_name": review.REPO, "id": 123, "fork": False, "private": False}
PR = {"number": 9, "state": "open", "merged": False, "draft": False,
      "base": {"sha": BASE, "ref": "main", "repo": REPO}, "head": {"sha": HEAD, "repo": REPO},
      "user": {"login": "alliecatowo"}, "author_association": "OWNER",
      "title": "never forward this", "changed_files": 1, "additions": 1, "deletions": 1}
DIFF = {"base_commit": {"sha": BASE}, "commits": [{"sha": HEAD}], "total_commits": 1, "files": [
    {"filename": "example.py", "status": "modified", "additions": 1, "deletions": 1,
     "changes": 2, "patch": "@@ -1 +1 @@\n-value = 1\n+value = 2"}]}
ENV = dict(PR="9", BASE_SHA=BASE, HEAD_SHA=HEAD, CI_RUN="10",
           GITHUB_REPOSITORY=review.REPO, GITHUB_EVENT_NAME="workflow_run",
           GITHUB_RUN_ATTEMPT="1",
           GITHUB_REPOSITORY_ID="123", TRUSTED_ID="123", GITHUB_REF="refs/heads/main",
           GITHUB_ACTOR="alliecatowo", GITHUB_WORKFLOW_SHA=BASE, GITHUB_SHA=BASE,
           GITHUB_WORKFLOW_REF=review.REPO + "/.github/workflows/approvabot-pr.yml@refs/heads/main",
           READ_TOKEN="example-only", RULE="fdrl_test", ACCOUNT="svac_test", WORKSPACE="wrkspc_test",
           ORG="00000000-0000-0000-0000-000000000000", ACTIONS_ID_TOKEN_REQUEST_TOKEN="example",
           ACTIONS_ID_TOKEN_REQUEST_URL="https://test.actions.githubusercontent.com/oidc?id=1")


SIGNAL = dict(id=10, workflow_id=11, path=".github/workflows/pr-source.yml", run_attempt=1,
              event="pull_request", status="completed", conclusion="success", head_sha=HEAD,
              actor={"login": "alliecatowo"}, triggering_actor={"login": "alliecatowo"},
              pull_requests=[PR], head_repository=REPO)


class TestReview(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        review.verify_engine(Path("engine/src/claude_review_gate"))

    def setUp(self):
        self.enterContext(patch.object(socket, "socket", side_effect=AssertionError("No network")))
        self.enterContext(patch.object(review, "call", side_effect=self.transport))
        self.pr = [deepcopy(PR) for _ in range(3)]
        self.diff = deepcopy(DIFF)
        self.claims = dict(event_name="workflow_run", repository=review.REPO,
                           repository_id="123", ref="refs/heads/main", workflow_ref=ENV["GITHUB_WORKFLOW_REF"],
                           workflow_sha=BASE, aud="https://api.anthropic.com", actor="alliecatowo")
        self.exchanges = 0
        self.bot_reviews = []
        self.messages = 0
        self.signal = deepcopy(SIGNAL)
        self.signal_blob = "c" * 40
        self.verdict = dict(schema_version="1.0", defensive_review_only=True, reviewed_head_sha=HEAD,
                            reviewed_base_sha=BASE, verdict="PASS", summary="Looks fine", findings=[])

    def transport(self, host, method, path, headers, body=None, **kwargs):
        if host == "api.github.com":
            self.assertEqual(method, "GET")
            route = path.removeprefix("/repos/alliecatowo/pgarbor")
            metadata = {
                "/actions/workflows/pr-source.yml": {"id": 11, "path": SIGNAL["path"], "state": "active"},
                "/actions/runs/10": self.signal,
                "/actions/runs/10/jobs?per_page=100": {"jobs": [dict(name="Check exact PR diff whitespace",
                    conclusion="success", run_attempt=1, head_sha=HEAD)], "total_count": 1},
                "/contents/.github/workflows/pr-source.yml?ref=" + BASE: {"sha": "c" * 40},
                "/contents/.github/workflows/pr-source.yml?ref=" + HEAD: {"sha": self.signal_blob},
                "": {"default_branch": "main", "id": 123},
                "/branches/main": {"commit": {"sha": BASE}},
                "/pulls/9/reviews?per_page=100": self.bot_reviews,
            }
            if route in metadata:
                return metadata[route]
            if path.endswith("/pulls/9"):
                return self.pr.pop(0)
            self.assertEqual(path, f"/repos/{review.REPO}/compare/{BASE}...{HEAD}")
            return self.diff
        if host == "test.actions.githubusercontent.com":
            self.assertEqual(method, "GET")
            claims = base64.urlsafe_b64encode(json.dumps(self.claims).encode()).decode().rstrip("=")
            return {"value": f"synthetic.{claims}.signature"}
        self.assertEqual((host, method), ("api.anthropic.com", "POST"))
        if path == "/v1/oauth/token":
            self.exchanges += 1
            return dict(token_type="Bearer", access_token="sk-ant-oat01-example",
                        scope="workspace:inference", expires_in=60)
        self.assertEqual(path, "/v1/messages")
        self.messages += 1
        self.assertLessEqual(len(body), 24000)
        self.assertIn(b"value = 2", body)
        self.assertNotIn(b"never forward this", body)
        payload = json.loads(body)
        self.assertNotIn("tools", payload)
        self.assertEqual(payload["model"], "claude-sonnet-5-5")
        self.assertEqual(payload["thinking"], {"type": "between_tools"})
        return dict(type="message", role="assistant", model=review.MODEL, stop_reason="end_turn",
                    content=[dict(type="text", text=json.dumps(self.verdict))],
                    usage=dict(input_tokens=800, output_tokens=90))

    def test_clean(self):
        self.assertIn("Clean", review.report(*review.review(ENV)))
        self.assertEqual((self.messages, self.pr), (1, []))

    def test_finding_requires_changed_line(self):
        finding = dict(file="example.py", line=1, side="RIGHT", evidence="value = 2",
                       severity="high", category="correctness", title="Wrong limit",
                       description="Value is too high", recommendation="Restore the limit")
        self.verdict["findings"] = [finding]
        summary = review.report(*review.review(ENV))
        self.assertIn("Needs attention", summary)
        self.assertIn("example.py:1", summary)
        self.assertNotIn("value = 2", summary)

    def test_invalid_finding(self):
        self.verdict["findings"] = [dict(file="example.py", line=2, side="RIGHT", evidence="fake",
                                         severity="high", category="correctness", title="Unverified",
                                         description="Example", recommendation="Example")]
        self.assertRaises(ValueError, review.review, ENV)

    def test_guards_precede_network(self):
        for key in ("PR", "HEAD_SHA", "BASE_SHA", "GITHUB_EVENT_NAME", "GITHUB_WORKFLOW_REF",
                    "GITHUB_ACTOR", "GITHUB_RUN_ATTEMPT", "CI_RUN",
                     "GITHUB_REPOSITORY_ID", "GITHUB_SHA"):
            with self.subTest(key=key):
                self.assertRaises(ValueError, review.review, dict(ENV, **{key: "wrong"}))
        review.call.assert_not_called()

    def test_invalid_signal_never_exchanges(self):
        for override in ({"workflow_id": 5}, {"event": "push"}, {"path": "other"},
                         {"head_sha": BASE}, {"run_attempt": 2}, {"pull_requests": []},
                         {"actor": {"login": "someone"}}, {"conclusion": "failure"}):
            with self.subTest(override=override):
                self.signal = dict(SIGNAL, **override)
                self.assertRaises(ValueError, review.review, ENV)
        self.signal = deepcopy(SIGNAL)
        self.signal_blob = "d" * 40
        self.assertRaises(ValueError, review.review, ENV)
        self.assertEqual((self.exchanges, self.messages), (0, 0))

    def test_wrong_issuer_claims_never_reach_exchange(self):
        expected = dict(self.claims)
        for key in expected:
            with self.subTest(key=key):
                self.pr = [deepcopy(PR) for _ in range(3)]
                self.claims = dict(expected, **{key: "wrong"})
                self.assertRaises(ValueError, review.review, ENV)
        self.assertEqual((self.exchanges, self.messages), (0, 0))

    def test_non_owner_and_draft_pr_never_exchange(self):
        for override in ({"draft": True}, {"user": {"login": "someone"}}, {"author_association": "MEMBER"}):
            self.pr = [dict(deepcopy(PR), **override)]
            self.assertRaises(ValueError, review.review, ENV)
        self.assertEqual((self.exchanges, self.messages), (0, 0))

    def test_previously_published_pair_skips_provider(self):
        self.bot_reviews.append(dict(user={"login": "github-actions[bot]"}, commit_id=HEAD,
                                     body=f"<!-- approvabot:9:{BASE}:{HEAD} -->"))
        self.assertIsNone(review.review(ENV))
        self.assertEqual(self.messages, 0)

    def test_no_forks(self):
        self.pr[0]["head"]["repo"] = dict(REPO, fork=True)
        self.assertRaises(ValueError, review.review, ENV)
        self.assertEqual(self.messages, 0)

    def test_stale_before_call(self):
        self.pr[1]["head"]["sha"] = "c" * 40
        self.assertRaises(ValueError, review.review, ENV)
        self.assertEqual(self.messages, 0)

    def test_stale_after_call(self):
        self.pr[2]["base"]["sha"] = "c" * 40
        self.assertRaises(ValueError, review.review, ENV)
        self.assertEqual(self.messages, 1)

    def test_wrong_verdict_base(self):
        self.verdict["reviewed_base_sha"] = "d" * 40
        self.assertRaises(ValueError, review.review, ENV)

    def test_truncated_compare(self):
        self.diff["truncated"] = True
        self.assertRaises(ValueError, review.review, ENV)
        self.assertEqual(self.messages, 0)

    def test_missing_patch(self):
        self.diff["files"][0]["patch"] = None
        self.assertRaises(ValueError, review.review, ENV)
        self.assertEqual(self.messages, 0)

    def test_large_patch(self):
        self.diff["files"][0]["patch"] += "x" * review.MAX_PATCH_BYTES
        self.assertRaises(ValueError, review.review, ENV)
        self.assertEqual(self.messages, 0)


if __name__ == "__main__":
    unittest.main()
