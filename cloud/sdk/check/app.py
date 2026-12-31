# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import os
from pgarbor_cloud import Client, CloudError

client = Client()
grant = client.connection()
assert grant["target"] == "project" and grant["branch"] == "review"
assert grant["writable"] and grant["id"] == os.environ["PGARBOR_GRANT_ID"]
result = client.query_at("SELECT id, $1::text FROM cloud_test", grant["revision"], branch="review", params=[None])
assert result["results"][0]["rows"][0][1] is None
sql = "UPDATE cloud_test SET id=id+$1::int RETURNING id"
next_save = client.save(sql, result["revision"], branch="review", params=["1"])
assert next_save["revision"] == result["revision"] + 1
try:
    client.query_at("SELECT 1", grant["revision"], branch="review")
except CloudError as error:
    assert error.status == 409
else:
    raise AssertionError("stale read accepted")
try:
    client.save(sql, result["revision"], branch="review", params=["1"])
except CloudError as error:
    assert error.status == 409
else:
    raise AssertionError("stale write accepted")
