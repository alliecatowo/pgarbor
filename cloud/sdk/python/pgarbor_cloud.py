# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"""Server-side client for PGArbor Cloud SQL."""
from http.client import HTTPSConnection
import base64
from collections.abc import Callable
import json
import os
import re
from typing import Literal, TypedDict


class Connection(TypedDict):
    id: str
    target: Literal["project", "preview"]
    branch: str | None
    writable: bool
    revision: int
    expires: int


class CloudError(Exception):
    def __init__(self, status: int):
        self.status = status
        super().__init__(f"PGArbor SQL HTTP {status}")


class Client:
    def __init__(self, token: str | None = None):
        if token is None:
            token = os.getenv("PGARBOR_SQL_TOKEN", "")
        if not re.fullmatch(r"pgas_[a-f0-9]{64}", token):
            raise ValueError("Missing or invalid PGArbor SQL token")
        self._credential = lambda: token

    @classmethod
    def vercel(cls, audience: str, provider: Callable[[str], str]) -> "Client":
        """Ask a server-side provider for the connection audience on every request."""
        if not isinstance(audience, str) or not re.fullmatch(
            r"https://pgarbor\.vercel\.app/api/free/sql/[a-f0-9]{8}(-[a-f0-9]{4}){3}-[a-f0-9]{12}", audience
        ) or not callable(provider):
            raise ValueError("Invalid PGArbor audience or provider")

        def credential():
            try:
                token = provider(audience)
                if isinstance(token, str) and len(token) <= 16377 and re.fullmatch(
                    r"[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+", token
                ):
                    data = token.split(".")[1]
                    claims = json.loads(base64.urlsafe_b64decode(data + "=" * (-len(data) % 4)))
                    if claims["aud"] == audience:
                        return token
            except Exception:
                pass
            raise ValueError("PGArbor identity unavailable or wrong audience")

        client = cls.__new__(cls)
        client._credential = credential
        return client

    def connection(self) -> Connection:
        """Inspect grant scope without executing SQL."""
        return self._request(None)

    @staticmethod
    def _revision(value: int) -> int:
        if type(value) is not int or not 1 <= value < 2**53:
            raise ValueError("Expected a positive project revision")
        return value

    def query_at(self, sql: str, revision: int, *, branch="main", params=None) -> dict:
        """Discard changes and reject a stale project revision."""
        return self._execute(sql, branch, params, self._revision(revision), False)

    def query(self, sql: str, *, branch="main", params=None) -> dict:
        """Execute on a disposable copy of the branch."""
        return self._execute(sql, branch, params, None, False)

    def save(self, sql: str, revision: int, *, branch="main", params=None) -> dict:
        """Save if the whole project is still at revision."""
        return self._execute(sql, branch, params, self._revision(revision), True)

    def _execute(self, sql, branch, params, revision, save):
        body = {"sql": sql, "branch": branch, "save": save}
        if revision is not None:
            body["revision"] = revision
        if params is not None:
            if not isinstance(params, (list, tuple)) or any(
                v is not None and not isinstance(v, str) for v in params
            ):
                raise TypeError("Expected text or null parameters")
            body["params"] = params
        return self._request(json.dumps(body, ensure_ascii=False).encode())

    def _request(self, payload):
        token = self._credential()
        conn = HTTPSConnection("pgarbor.vercel.app", timeout=20)
        try:
            headers = {"Authorization": "Bearer " + token}
            if payload is None:
                conn.request("GET", "/api/free/sql/connection", None, headers)
            else:
                headers["Content-Type"] = "application/json"
                conn.request("POST", "/api/free/sql", payload, headers)
            response = conn.getresponse()
            if response.status != 200:
                raise CloudError(response.status)
            return json.load(response)
        finally:
            conn.close()
