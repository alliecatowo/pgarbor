# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
from pgarbor_cloud import Client, CloudError

client = Client()
result = client.query("SELECT id, $1::text FROM cloud_test", branch="review", params=[None])
assert result["results"][0]["rows"][0][1] is None
sql = "UPDATE cloud_test SET id=id+$1::int RETURNING id"
next_save = client.save(sql, result["revision"], branch="review", params=["1"])
assert next_save["revision"] == result["revision"] + 1
try:
    client.save(sql, result["revision"], branch="review", params=["1"])
except CloudError as error:
    assert error.status == 409
else:
    raise AssertionError("stale write accepted")
