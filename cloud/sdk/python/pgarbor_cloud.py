# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"""Server-side client for PGArbor Cloud SQL."""
from http.client import HTTPSConnection
import json
import os
import re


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
        self._token = token

    def query(self, sql: str, *, branch="main", params=None) -> dict:
        """Execute on a disposable copy of the branch."""
        return self._execute(sql, branch, params, None)

    def save(self, sql: str, revision: int, *, branch="main", params=None) -> dict:
        """Save if the whole project is still at revision."""
        if type(revision) is not int or not 1 <= revision < 2**53:
            raise ValueError("Expected a positive project revision")
        return self._execute(sql, branch, params, revision)

    def _execute(self, sql, branch, params, revision):
        body = {"sql": sql, "branch": branch, "save": revision is not None}
        if revision is not None:
            body["revision"] = revision
        if params is not None:
            if not isinstance(params, (list, tuple)) or any(
                v is not None and not isinstance(v, str) for v in params
            ):
                raise TypeError("Expected text or null parameters")
            body["params"] = params
        conn = HTTPSConnection("pgarbor.vercel.app", timeout=20)
        try:
            conn.request(
                "POST", "/api/free/sql", json.dumps(body, ensure_ascii=False).encode(),
                {"Authorization": "Bearer " + self._token,
                 "Content-Type": "application/json"},
            )
            response = conn.getresponse()
            if response.status != 200:
                raise CloudError(response.status)
            return json.load(response)
        finally:
            conn.close()
