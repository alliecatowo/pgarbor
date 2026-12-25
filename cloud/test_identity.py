import json
import os
from pathlib import Path
import sqlite3
import tempfile
import time
import unittest
from unittest.mock import patch

import jwt
from cryptography.hazmat.primitives.asymmetric import rsa

from web import app_for
from workload import ISSUER


class IdentityTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.app = app_for(self.root, local=True)
        self.app.config.update(TESTING=True, WTF_CSRF_ENABLED=False)
        self.client = self.app.test_client()
        self.org = self.client.post("/organizations", data={"name":"Maple"}).location
        self.id = self.org.split("/")[-1]
        self.team = self.client.post("/teams", data={"org": self.id, "name":"API"}).location
        self.env = dict(OIDC_ISSUER="https://id.example.org", PUBLIC_ORIGIN="https://ops.example.org",
                        OIDC_TEAM_CREATORS="[]", OIDC_CLIENT_ID="test", OIDC_CLIENT_SECRET="test")

    def remote(self):
        with patch.dict(os.environ, self.env):
            app = app_for(self.root)
        app.config.update(TESTING=True, WTF_CSRF_ENABLED=False,
                          SERVER_NAME="ops.example.org", PREFERRED_URL_SCHEME="https")
        return app.test_client()

    def test_directory_and_removal(self):
        other = self.client.post("/teams", data={"name":"Independent"}).location
        sibling = self.client.post("/teams", data={"org":self.id, "name":"Web"}).location
        c = self.remote()
        with c.session_transaction() as session:
            session["actor"] = "sam"
        self.assertEqual(c.get(self.org).status_code, 404)
        self.client.post(self.org + "/membership", data={"subject":"sam","action":"add"})
        self.assertIn(b"Maple", c.get(self.org).data)
        self.assertNotIn(b"Independent", c.get(self.org).data)
        self.assertEqual(c.get(self.team).status_code, 404)
        self.assertEqual(c.post("/teams", data={"org": self.id,"name":"Extra"}).status_code,404)
        for team in [self.team, sibling, other]:
            self.client.post(team + "/grant", data={"subject":"sam","role":"viewer"})
            self.assertEqual(c.get(team).status_code,200)
        self.client.post(self.org + "/membership",data={"subject":"sam","action":"remove"})
        for path in [self.org, self.team, sibling]:
            self.assertEqual(c.get(path).status_code,404)
        self.assertEqual(c.get(other).status_code,200)
        self.assertEqual(self.client.post(self.org + "/membership",
                         data={"subject":"operator","action":"remove"}).status_code,400)

    def test_legacy_migration(self):
        db = sqlite3.connect(self.root / "teams.sqlite")
        self.addCleanup(db.close)
        with db:
            for team in ["old1", "old2"]:
                db.execute("INSERT INTO teams VALUES(?, 'Old')", (team,))
                db.execute("INSERT INTO members VALUES(?, 'operator','owner')", (team,))
        for _ in range(2):
            app_for(self.root, local=True)
        self.assertEqual(db.execute("SELECT count(DISTINCT org) FROM team_org").fetchone()[0], 3)
        self.assertEqual(self.client.get("/teams/old1").status_code,200)

    def test_workload(self):
        team = self.team.split("/")[-1]
        path = "/api" + self.team + "/usage"
        self.assertEqual(self.client.get(path).status_code,404)
        repo = "example/maple"
        policy = dict(repository=repo,repository_id="123",repository_owner_id="456",
                      environment="ops",sub="repo:example/maple:environment:ops")
        self.env["PGARBOR_WORKLOADS"] = json.dumps({team:dict(policy,org=self.id,workflow="usage.yml")})
        c = self.remote()
        self.assertEqual(c.get(path).status_code,403)
        now = int(time.time())
        claims = dict(policy,iss=ISSUER,aud=self.env["PUBLIC_ORIGIN"]+path,iat=now,
                      exp=now+300,nbf=now,jti="test-event",ref="refs/heads/main",
                      workflow_ref=repo+"/.github/workflows/usage.yml@refs/heads/main",
                      event_name="workflow_dispatch")
        key = rsa.generate_private_key(public_exponent=65537,key_size=2048)
        with patch("workload.jwt.PyJWKClient.get_signing_key_from_jwt") as signing:
            signing.return_value.key = key.public_key()
            def request(**change):
                token = jwt.encode({**claims, **change}, key, algorithm="RS256")
                return c.get(path, headers={"Authorization":"Bearer "+token})
            result = request()
            self.assertEqual(result.status_code,200)
            self.assertEqual(result.json["due_usd_cents"],0)
            for field in ["repository_id","repository_owner_id","workflow_ref","ref","event_name",
                          "environment","sub","iss","aud","repository"]:
                self.assertEqual(request(**{field:"different"}).status_code,403,field)
            self.assertEqual(request(exp=now-1).status_code,403)
            self.assertEqual(request(exp=now+3600).status_code,403)
            self.assertEqual(c.get(self.team).location, "/login")
