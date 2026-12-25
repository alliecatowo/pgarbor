"""Opt-in GitHub Actions identity for a single team's usage report."""
import json
import re

import jwt

ISSUER = "https://token.actions.githubusercontent.com"


class Workloads:
    def __init__(self, origin, config):
        self.origin = origin
        self.rules = json.loads(config)
        if not isinstance(self.rules, dict):
            raise ValueError("Expected team policies")
        for team, rule in self.rules.items():
            if not re.fullmatch("[0-9a-f]{32}", team) or not isinstance(rule, dict):
                raise ValueError("Invalid workload policy")
            expected = {
                "org": "[0-9a-f]{32}",
                "repository": r"[A-Za-z0-9-]+/[A-Za-z0-9_.-]+",
                "repository_id": "[1-9][0-9]*",
                "repository_owner_id": "[1-9][0-9]*",
                "workflow": r"[A-Za-z0-9_-]+\.ya?ml",
                "environment": "[A-Za-z0-9_-]+",
                "sub": r"[^\s]{1,512}",
            }
            if rule.keys() != expected.keys() or any(
                not isinstance(rule[k], str) or not re.fullmatch(pattern, rule[k])
                for k, pattern in expected.items()
            ):
                raise ValueError("Invalid workload claims")
        self.keys = jwt.PyJWKClient(ISSUER + "/.well-known/jwks", timeout=4)

    def allows(self, team, org, token):
        rule = self.rules.get(team)
        if not rule or rule["org"] != org or not token or len(token) > 16384:
            return False
        try:
            key = self.keys.get_signing_key_from_jwt(token)
            claims = jwt.decode(
                token, key.key, algorithms=["RS256"], issuer=ISSUER,
                audience=f"{self.origin}/api/teams/{team}/usage",
                options={"require": ["exp", "iat", "nbf", "sub", "jti"], "strict_aud": True},
            )
        except (jwt.PyJWTError, TypeError, ValueError, OverflowError):
            return False
        expected = {k: rule[k] for k in (
            "repository", "repository_id", "repository_owner_id", "environment", "sub"
        )}
        expected.update(
            workflow_ref=f"{rule['repository']}/.github/workflows/{rule['workflow']}@refs/heads/main",
            ref="refs/heads/main", event_name="workflow_dispatch",
        )
        return (type(claims["iat"]) is int and type(claims["exp"]) is int
                and 0 < claims["exp"] - claims["iat"] <= 600
                and all(claims.get(k) == v for k, v in expected.items()))
