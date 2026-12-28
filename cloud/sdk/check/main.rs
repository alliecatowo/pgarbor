// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
use pgarbor_cloud::{Client, Error, Query};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::from_env()?;
    let first = client.query(Query {
        branch: "review",
        sql: "SELECT id, $1::text FROM cloud_test",
        params: Some(&[None]),
    })?;
    assert_eq!(first.results[0].rows[0][1], None);
    let write = || Query {
        branch: "review",
        sql: "UPDATE cloud_test SET id=id+$1::int RETURNING id",
        params: Some(&[Some("1")]),
    };
    let next = client.save(write(), first.revision)?;
    assert_eq!(next.revision, first.revision + 1);
    assert!(matches!(client.save(write(), first.revision), Err(Error::Http(409))));
    Ok(())
}
