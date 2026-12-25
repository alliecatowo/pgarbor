"""Manual main-branch check using a real Actions identity and a disposable app."""
import json
import os
from pathlib import Path
import sqlite3
import tempfile
from contextlib import closing

import requests

from web import app_for


def verify(root):
    origin = "https://control.example.invalid"
    # Seed an empty directory without a public listener or external identity provider.
    seed = app_for(root, local=True)
    seed.config.update(TESTING=True, WTF_CSRF_ENABLED=False)
    team = seed.test_client().post("/teams", data={"name": "Fixture"}).location.split("/")[-1]
    with closing(sqlite3.connect(root / "teams.sqlite")) as db:
        org = db.execute("SELECT org FROM team_org WHERE team=?", (team,)).fetchone()[0]
    policy = {
        "org": org, "repository": "alliecatowo/pgarbor",
        "repository_id": "1421069850", "repository_owner_id": "98134425",
        "environment": "identity-test", "workflow": "workload-identity.yml",
        "sub": "repo:alliecatowo@98134425/pgarbor@1421069850:environment:identity-test",
    }
    os.environ.update(PUBLIC_ORIGIN=origin, OIDC_ISSUER="https://id.example.invalid",
                      OIDC_TEAM_CREATORS="[]", OIDC_CLIENT_ID="fixture", OIDC_CLIENT_SECRET="fixture",
                      PGARBOR_WORKLOADS=json.dumps({team: policy}))
    client = app_for(root).test_client()
    path = f"/api/teams/{team}/usage"
    response = requests.get(
        os.environ["ACTIONS_ID_TOKEN_REQUEST_URL"],
        headers={"Authorization": "Bearer " + os.environ["ACTIONS_ID_TOKEN_REQUEST_TOKEN"]},
        params={"audience": origin + path}, timeout=10, allow_redirects=False,
    )
    if response.status_code != 200:
        raise RuntimeError("GitHub identity unavailable")
    result = client.get(path, base_url=origin,
                        headers={"Authorization": "Bearer " + response.json()["value"]})
    if result.status_code != 200 or result.json.get("simulation") is not True:
        raise RuntimeError("Federated usage check failed")
    print("GitHub identity verified against disposable team usage")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root:
        verify(Path(root))
