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
