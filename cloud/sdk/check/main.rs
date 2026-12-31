// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
use pgarbor_cloud::{Client, Error, Query};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::from_env()?;
    let grant = client.connection()?;
    assert_eq!(grant.target, "project");
    assert_eq!(grant.branch.as_deref(), Some("review"));
    assert!(grant.writable);
    assert_eq!(grant.id, std::env::var("PGARBOR_GRANT_ID")?);
    let first = client.query_at(Query {
        branch: "review",
        sql: "SELECT id, $1::text FROM cloud_test",
        params: Some(&[None]),
    }, grant.revision)?;
    assert_eq!(first.results[0].rows[0][1], None);
    let write = || Query {
        branch: "review",
        sql: "UPDATE cloud_test SET id=id+$1::int RETURNING id",
        params: Some(&[Some("1")]),
    };
    let next = client.save(write(), first.revision)?;
    assert_eq!(next.revision, first.revision + 1);
    let read = Query { branch: "review", sql: "SELECT 1", params: None };
    assert!(matches!(client.query_at(read, grant.revision), Err(Error::Http(409))));
    assert!(matches!(client.save(write(), first.revision), Err(Error::Http(409))));
    Ok(())
}
