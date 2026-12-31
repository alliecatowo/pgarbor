# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
from unittest import TestCase, mock
import json
from pgarbor_cloud import Client, CloudError


class TestClient(TestCase):
    @mock.patch("pgarbor_cloud.HTTPSConnection")
    def test_save(self, connect):
        token = "pgas_" + "a" * 64
        conn = connect.return_value
        conn.getresponse.return_value.status = 409
        with self.assertRaises(CloudError) as error:
            Client(token).save("SELECT $1,$2", 8, branch="trial", params=["a", None])
        self.assertEqual(error.exception.status, 409)
        conn.request.assert_called_once()
        _, path, data, headers = conn.request.call_args.args
        self.assertEqual(path, "/api/free/sql")
        self.assertEqual(headers["Authorization"], "Bearer " + token)
        self.assertEqual(json.loads(data), dict(sql="SELECT $1,$2", save=True,
                         revision=8, branch="trial", params=["a", None]))
        conn.close.assert_called_once()

    @mock.patch("pgarbor_cloud.HTTPSConnection")
    def test_identity(self, connect):
        import base64
        audience = "https://pgarbor.vercel.app/api/free/sql/12345678-1234-4321-8123-123456789abc"
        conn = connect.return_value
        conn.getresponse.return_value.status = 401

        def jwt(aud, n):
            payload = json.dumps({"aud": aud}).encode()
            return f"test.{base64.urlsafe_b64encode(payload).decode().rstrip('=')}.{n}"

        issued = iter([1, 2])
        db = Client.vercel(audience, lambda aud: jwt(aud, next(issued)))
        for n, call in enumerate([lambda: db.query("SELECT 1"), lambda: db.save("SELECT 2", 2)], 1):
            with self.assertRaises(CloudError):
                call()
            headers = conn.request.call_args.args[-1]
            self.assertEqual(headers["Authorization"], "Bearer " + jwt(audience, n))
        for bad in [jwt("other", 1), jwt([audience], 1), "invalid", jwt(audience, 1) + "\n"]:
            with self.assertRaises(ValueError):
                Client.vercel(audience, lambda _: bad).query("SELECT 1")
        with self.assertRaisesRegex(ValueError, "identity unavailable"):
            db.query("SELECT 1")
        self.assertEqual(conn.request.call_count, 2)

    @mock.patch("pgarbor_cloud.HTTPSConnection")
    def test_connection(self, connect):
        db = Client("pgas_" + "a" * 64)
        conn = connect.return_value
        conn.getresponse.return_value.status = 200
        conn.getresponse.return_value.read.return_value = b'{"revision":8,"branch":null}'
        grant = db.connection()
        self.assertEqual(conn.request.call_args.args[:3], ("GET", "/api/free/sql/connection", None))
        self.assertIsNone(grant["branch"])
        with self.assertRaises(ValueError):
            db.query_at("SELECT 1", None)
        db.query_at("SELECT 1", grant["revision"])
        self.assertEqual(json.loads(conn.request.call_args.args[2]),
                         dict(sql="SELECT 1", revision=8, branch="main", save=False))
