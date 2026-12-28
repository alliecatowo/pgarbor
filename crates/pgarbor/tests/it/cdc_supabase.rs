//! Integration tests for Wave 18 Lane 2:
//! - In-executor live CDC (`Engine` shared `LogicalChangeLog` / `LogicalSlotManager` + INSERT/UPDATE/DELETE/TRUNCATE)
//! - Core Supabase extensions: `pgjwt`, `supabase_vault`, `pg_cron`, `pg_net`.

use std::time::Duration;

use pgarbor::{BranchRef, Database, SessionOptions, StatementResult};
use pgarbor_core::logical_changes::{
    LogicalChangeKind, LogicalColumnValue, OriginFilter, WalLevel,
};
use pgarbor_core::logical_slots::CreateSlotOptions;
use pgarbor_core::SessionRequest;
use pgarbor_types::Datum;

fn new_db() -> Database {
    Database::in_memory().expect("in-memory database")
}

fn first_rows(out: Vec<pgarbor::StatementOutput>) -> Vec<Vec<Datum>> {
    match out.into_iter().next().expect("statement output").result {
        StatementResult::Rows { rows, .. } => rows,
        other => panic!("expected Rows, got {other:?}"),
    }
}

#[test]
fn pgjwt_sign_verify_and_tamper_reject() {
    let db = new_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE EXTENSION pgjwt").expect("create pgjwt");

    // url_encode / url_decode roundtrip
    let enc = first_rows(
        s.simple_query("SELECT url_encode('hello world'::bytea)")
            .expect("url_encode"),
    );
    let encoded = enc[0][0].as_str().expect("text").to_owned();
    assert!(!encoded.contains('='), "base64url must be unpadded");
    let dec = first_rows(
        s.simple_query(&format!(
            "SELECT convert_from(url_decode('{encoded}'), 'UTF8')"
        ))
        .expect("url_decode"),
    );
    assert_eq!(dec[0][0].as_str(), Some("hello world"));

    for alg in ["HS256", "HS384", "HS512"] {
        let signed = first_rows(
            s.simple_query(&format!(
                "SELECT sign('{{\"sub\":\"user-1\",\"role\":\"authenticated\"}}'::json, 'top-secret', '{alg}')"
            ))
            .expect("sign"),
        );
        let token = signed[0][0].as_str().expect("token").to_owned();
        assert_eq!(token.split('.').count(), 3);

        let verified = first_rows(
            s.simple_query(&format!(
                "SELECT header::text, payload::text, valid FROM verify('{token}', 'top-secret', '{alg}')"
            ))
            .expect("verify"),
        );
        assert_eq!(verified.len(), 1);
        assert!(verified[0][0].as_str().unwrap().contains(alg));
        assert!(verified[0][1].as_str().unwrap().contains("authenticated"));
        assert_eq!(verified[0][2], Datum::Bool(true));

        // Wrong secret must return valid = false.
        let bad_key = first_rows(
            s.simple_query(&format!(
                "SELECT valid FROM verify('{token}', 'wrong-secret', '{alg}')"
            ))
            .expect("verify bad key"),
        );
        assert_eq!(bad_key[0][0], Datum::Bool(false));

        // Tampered payload must return valid = false.
        let parts: Vec<&str> = token.split('.').collect();
        let forged_q = first_rows(
            s.simple_query(
                "SELECT url_encode('{\"sub\":\"user-1\",\"role\":\"service_role\"}'::bytea)",
            )
            .expect("forged payload"),
        );
        let forged = forged_q[0][0].as_str().expect("forged");
        let tampered = format!("{}.{}.{}", parts[0], forged, parts[2]);
        let bad_sig = first_rows(
            s.simple_query(&format!(
                "SELECT valid FROM verify('{tampered}', 'top-secret', '{alg}')"
            ))
            .expect("verify tamper"),
        );
        assert_eq!(bad_sig[0][0], Datum::Bool(false));
    }

    // Default algorithm is HS256.
    let def_tok = first_rows(
        s.simple_query("SELECT sign('{\"ok\":true}'::json, 'my-key')")
            .expect("default sign"),
    )[0][0]
        .as_str()
        .expect("tok")
        .to_owned();
    let def_ver = first_rows(
        s.simple_query(&format!("SELECT valid FROM verify('{def_tok}', 'my-key')"))
            .expect("default verify"),
    );
    assert_eq!(def_ver[0][0], Datum::Bool(true));

    // Unsupported algorithm rejected.
    assert!(s
        .simple_query("SELECT sign('{\"a\":1}'::json, 'k', 'NONE')")
        .is_err());
}

#[test]
fn supabase_vault_create_update_decrypt_roundtrip() {
    let db = new_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE EXTENSION supabase_vault").expect("create vault");

    let secret_plain = "sk_live_9988776655_super_secret";
    let created = first_rows(
        s.simple_query(&format!(
            "SELECT vault.create_secret('{secret_plain}', 'stripe_key', 'production API key')::text"
        ))
        .expect("create_secret"),
    );
    let secret_id = created[0][0].as_str().expect("uuid").to_owned();

    // Stored value MUST be encrypted, NOT plaintext.
    let raw = first_rows(
        s.simple_query(&format!(
            "SELECT secret, name, description FROM vault.secrets WHERE id = '{secret_id}'::uuid"
        ))
        .expect("select raw secret"),
    );
    let stored_cipher = raw[0][0].as_str().expect("cipher");
    assert_ne!(stored_cipher, secret_plain);
    assert!(!stored_cipher.contains("sk_live"));
    assert_eq!(raw[0][1].as_str(), Some("stripe_key"));
    assert_eq!(raw[0][2].as_str(), Some("production API key"));

    // Decrypted view returns exact plaintext.
    let dec = first_rows(
        s.simple_query(&format!(
            "SELECT decrypted_secret, name, description FROM vault.decrypted_secrets WHERE id = '{secret_id}'::uuid"
        ))
        .expect("select decrypted"),
    );
    assert_eq!(dec[0][0].as_str(), Some(secret_plain));

    // Update secret and description.
    let updated_plain = "sk_live_rotated_2027_secret";
    s.simple_query(&format!(
        "SELECT vault.update_secret('{secret_id}'::uuid, '{updated_plain}', NULL, 'rotated key')"
    ))
    .expect("update_secret");

    let raw2 = first_rows(
        s.simple_query(&format!(
            "SELECT secret FROM vault.secrets WHERE id = '{secret_id}'::uuid"
        ))
        .expect("select raw updated"),
    );
    let stored_cipher2 = raw2[0][0].as_str().expect("cipher2");
    assert_ne!(stored_cipher2, updated_plain);
    assert_ne!(stored_cipher2, stored_cipher);

    let dec2 = first_rows(
        s.simple_query(&format!(
            "SELECT decrypted_secret, name, description FROM vault.decrypted_secrets WHERE id = '{secret_id}'::uuid"
        ))
        .expect("select decrypted updated"),
    );
    assert_eq!(dec2[0][0].as_str(), Some(updated_plain));
    assert_eq!(dec2[0][1].as_str(), Some("stripe_key"));
    assert_eq!(dec2[0][2].as_str(), Some("rotated key"));

    // Switching vault.encryption_key GUC must fail authentication.
    s.simple_query("SET vault.encryption_key = 'different-master-key-1234567890'")
        .expect("set guc");
    assert!(s
        .simple_query(&format!(
            "SELECT decrypted_secret FROM vault.decrypted_secrets WHERE id = '{secret_id}'::uuid"
        ))
        .is_err());
}

#[test]
fn pg_cron_schedule_alter_unschedule_and_tick() {
    let db = new_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE EXTENSION pg_cron").expect("create pg_cron");
    s.simple_query("CREATE TABLE cron_hits (id int generated always as identity, note text)")
        .expect("create hits");

    // Invalid cron expressions must be rejected.
    for bad in ["60 * * * *", "0 0 * *", "0 */0 * * *", "90 seconds"] {
        assert!(
            s.simple_query(&format!("SELECT cron.schedule('{bad}', 'SELECT 1')"))
                .is_err(),
            "expected invalid schedule rejected: {bad}"
        );
    }

    // Unnamed schedule.
    let j1 = first_rows(
        s.simple_query("SELECT cron.schedule('*/5 * * * *', 'INSERT INTO cron_hits (note) VALUES (''tick'')')")
            .expect("schedule 1"),
    );
    let job1_id = match &j1[0][0] {
        Datum::Int8(n) => *n,
        other => panic!("expected int8 jobid, got {other:?}"),
    };

    // Named schedule + upsert.
    let j2 = first_rows(
        s.simple_query("SELECT cron.schedule('nightly', '@daily', 'SELECT 1')")
            .expect("schedule named"),
    );
    let job2_id = match &j2[0][0] {
        Datum::Int8(n) => *n,
        other => panic!("expected int8 jobid, got {other:?}"),
    };
    let j2_upsert = first_rows(
        s.simple_query("SELECT cron.schedule('nightly', '0 3 * * *', 'SELECT 2')")
            .expect("upsert named"),
    );
    let job2_id_after = match &j2_upsert[0][0] {
        Datum::Int8(n) => *n,
        other => panic!("expected int8 jobid, got {other:?}"),
    };
    assert_eq!(job2_id, job2_id_after);

    // Alter job.
    s.simple_query(&format!(
        "SELECT cron.alter_job({job2_id}, schedule := '0 4 * * *', active := false)"
    ))
    .expect("alter_job");
    let check_j2 = first_rows(
        s.simple_query(&format!("SELECT schedule, command, active FROM cron.job WHERE jobid = {job2_id}"))
            .expect("select job2"),
    );
    assert_eq!(check_j2[0][0].as_str(), Some("0 4 * * *"));
    assert_eq!(check_j2[0][1].as_str(), Some("SELECT 2"));
    assert_eq!(check_j2[0][2], Datum::Bool(false));

    // Tick at unix_secs=300 (matches */5 * * * *, skips inactive nightly).
    let ran = db.run_cron_tick("main", 300).expect("cron tick");
    assert_eq!(ran, 1);
    let hits = first_rows(s.simple_query("SELECT count(*) FROM cron_hits").expect("hits"));
    assert_eq!(hits[0][0], Datum::Int8(1));
    let details = first_rows(
        s.simple_query(&format!("SELECT status FROM cron.job_run_details WHERE jobid = {job1_id}"))
            .expect("run details"),
    );
    assert_eq!(details[0][0].as_str(), Some("succeeded"));

    // Unschedule by id and by name.
    let u1 = first_rows(
        s.simple_query(&format!("SELECT cron.unschedule({job1_id})"))
            .expect("unschedule id"),
    );
    assert_eq!(u1[0][0], Datum::Bool(true));
    let u1_again = first_rows(
        s.simple_query(&format!("SELECT cron.unschedule({job1_id})"))
            .expect("unschedule id again"),
    );
    assert_eq!(u1_again[0][0], Datum::Bool(false));
    let u2 = first_rows(
        s.simple_query("SELECT cron.unschedule('nightly')")
            .expect("unschedule name"),
    );
    assert_eq!(u2[0][0], Datum::Bool(true));
}

#[test]
fn in_executor_live_cdc_captures_insert_update_delete_truncate() {
    let db = new_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE items (id int primary key, label text); \
         CREATE PUBLICATION pub_items FOR TABLE items;",
    )
    .expect("setup");

    // Zero overhead path: no slots yet.
    let engine = db.engine();
    assert!(!engine.has_logical_slots());

    // Create a logical slot directly on Engine's shared LogicalSlotManager.
    let branch_rec = engine
        .branches()
        .get(&BranchRef::Name("main".into()))
        .expect("main branch");
    let branch_id = branch_rec.id;
    let db_oid = 5u32;
    let handle = engine
        .attach_session(&SessionRequest {
            branch: BranchRef::Id(branch_id),
            database_oid: db_oid,
            database_name: "postgres".into(),
            user: "postgres".into(),
            authenticated_role: 10,
            application_name: "cdc-test".into(),
            client_addr: None,
            client_port: None,
            server_addr: None,
            server_port: None,
            tls: None,
            cancel_key_len: 4,
            internal: true,
            autovacuum: false,
        })
        .expect("attach");
    let mut opts = CreateSlotOptions::new("cdc_slot", "pgoutput");
    opts.wal_level = WalLevel::Logical;
    let created = engine
        .logical_slots()
        .create_slot(
            engine,
            &handle,
            &opts,
            engine.logical_change_log(),
            Some(Duration::from_secs(5)),
        )
        .expect("create_slot");
    drop(handle);
    assert!(engine.has_logical_slots());

    // Execute real SQL DML + rolled-back transaction + TRUNCATE.
    s.simple_query("INSERT INTO items VALUES (1, 'first')")
        .expect("insert");
    s.simple_query("UPDATE items SET label = 'updated' WHERE id = 1")
        .expect("update");
    s.simple_query("BEGIN; INSERT INTO items VALUES (99, 'rolled_back'); ROLLBACK")
        .expect("rollback");
    s.simple_query("DELETE FROM items WHERE id = 1")
        .expect("delete");
    s.simple_query("INSERT INTO items VALUES (2, 'to_truncate')")
        .expect("insert 2");
    s.simple_query("TRUNCATE items").expect("truncate");

    let commits = engine.logical_change_log().commits_since(
        branch_id,
        db_oid,
        created.consistent_point_lsn,
        OriginFilter::Any,
    );

    let mut saw_insert = false;
    let mut saw_update = false;
    let mut saw_delete = false;
    let mut saw_truncate = false;
    let mut saw_rollback = false;
    let mut saw_relation = false;

    for rec in &commits {
        for ev in &rec.changes {
            match &ev.kind {
                LogicalChangeKind::Relation(rel) if rel.name == "items" => {
                    saw_relation = true;
                }
                LogicalChangeKind::Insert { new_tuple, .. } => {
                    if new_tuple.values
                        == vec![
                            LogicalColumnValue::Text("1".into()),
                            LogicalColumnValue::Text("first".into()),
                        ]
                    {
                        saw_insert = true;
                    }
                    if new_tuple.values.iter().any(|v| {
                        matches!(v, LogicalColumnValue::Text(t) if t == "rolled_back")
                    }) {
                        saw_rollback = true;
                    }
                }
                LogicalChangeKind::Update { old_key, new_tuple, .. } => {
                    assert_eq!(
                        old_key.as_ref().map(|k| &k.values),
                        Some(&vec![LogicalColumnValue::Text("1".into())])
                    );
                    if new_tuple.values
                        == vec![
                            LogicalColumnValue::Text("1".into()),
                            LogicalColumnValue::Text("updated".into()),
                        ]
                    {
                        saw_update = true;
                    }
                }
                LogicalChangeKind::Delete { old_key, .. } => {
                    if old_key.as_ref().map(|k| &k.values)
                        == Some(&vec![LogicalColumnValue::Text("1".into())])
                    {
                        saw_delete = true;
                    }
                }
                LogicalChangeKind::Truncate { rel_ids, .. } if !rel_ids.is_empty() => {
                    saw_truncate = true;
                }
                _ => {}
            }
        }
    }

    assert!(saw_relation, "expected Relation event for items");
    assert!(saw_insert, "expected committed INSERT event");
    assert!(saw_update, "expected committed UPDATE event");
    assert!(saw_delete, "expected committed DELETE event");
    assert!(saw_truncate, "expected committed TRUNCATE event");
    assert!(!saw_rollback, "rolled-back INSERT must never appear in LogicalChangeLog");
}

#[test]
fn pg_net_queue_validation_and_collect_response() {
    let db = new_db();
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE EXTENSION pg_net").expect("create pg_net");

    // Verify extension version.
    let ver = first_rows(
        s.simple_query("SELECT extversion FROM pg_extension WHERE extname = 'pg_net'")
            .expect("extversion"),
    );
    assert_eq!(ver[0][0].as_str(), Some("0.14.0"));

    // Invalid URL schemes and malformed params/timeouts must be rejected.
    for bad in [
        "SELECT net.http_get('ftp://example.com/file')",
        "SELECT net.http_get('file:///etc/passwd')",
        "SELECT net.http_get('https://')",
        "SELECT net.http_get('https://example.com', '[1,2]'::jsonb)",
        "SELECT net.http_get('https://example.com', '{}'::jsonb, '{}'::jsonb, 0)",
        "SELECT net.http_post('javascript:alert(1)')",
        "SELECT net.http_delete('not-a-url')",
    ] {
        assert!(
            s.simple_query(bad).is_err(),
            "expected pg_net validation failure for: {bad}"
        );
    }

    // Queue GET, POST, DELETE requests and verify sequential ids.
    let g = first_rows(
        s.simple_query(
            "SELECT net.http_get('https://api.example.com/items?existing=1', '{\"q\":\"hello world\",\"page\":2}'::jsonb, '{\"X-Trace\":\"abc\"}'::jsonb, 3000)",
        )
        .expect("http_get"),
    );
    let get_id = match &g[0][0] {
        Datum::Int8(n) => *n,
        other => panic!("expected int8 id, got {other:?}"),
    };

    let p = first_rows(
        s.simple_query(
            "SELECT net.http_post('https://api.example.com/hooks', '{\"event\":\"signup\"}'::jsonb, '{\"src\":\"db\"}'::jsonb, '{\"Content-Type\":\"application/json\"}'::jsonb)",
        )
        .expect("http_post"),
    );
    let post_id = match &p[0][0] {
        Datum::Int8(n) => *n,
        other => panic!("expected int8 id, got {other:?}"),
    };

    let d = first_rows(
        s.simple_query("SELECT net.http_delete('https://api.example.com/items/42')")
            .expect("http_delete"),
    );
    let del_id = match &d[0][0] {
        Datum::Int8(n) => *n,
        other => panic!("expected int8 id, got {other:?}"),
    };

    assert_eq!(post_id, get_id + 1);
    assert_eq!(del_id, post_id + 1);

    // Inspect queued rows.
    let q = first_rows(
        s.simple_query(
            "SELECT id, method, url, headers->>'X-Trace', convert_from(body, 'UTF8'), timeout_milliseconds \
             FROM net.http_request_queue ORDER BY id",
        )
        .expect("queue rows"),
    );
    assert_eq!(q.len(), 3);
    assert_eq!(q[0][1].as_str(), Some("GET"));
    assert_eq!(
        q[0][2].as_str(),
        Some("https://api.example.com/items?existing=1&q=hello%20world&page=2")
    );
    assert_eq!(q[0][3].as_str(), Some("abc"));
    assert_eq!(q[0][4], Datum::Null);
    assert_eq!(q[0][5], Datum::Int4(3000));

    assert_eq!(q[1][1].as_str(), Some("POST"));
    assert_eq!(q[1][2].as_str(), Some("https://api.example.com/hooks?src=db"));
    assert_eq!(q[1][4].as_str(), Some("{\"event\": \"signup\"}"));
    assert_eq!(q[1][5], Datum::Int4(5000));

    assert_eq!(q[2][1].as_str(), Some("DELETE"));
    assert_eq!(q[2][2].as_str(), Some("https://api.example.com/items/42"));

    // Pending response before worker populates net._http_response.
    let pending = first_rows(
        s.simple_query(&format!(
            "SELECT status, status_code FROM net.http_collect_response({get_id})"
        ))
        .expect("collect pending"),
    );
    assert_eq!(pending[0][0].as_str(), Some("PENDING"));
    assert_eq!(pending[0][1], Datum::Null);

    // Missing request id reports ERROR.
    let missing = first_rows(
        s.simple_query("SELECT status, error_msg FROM net.http_collect_response(999999)")
            .expect("collect missing"),
    );
    assert_eq!(missing[0][0].as_str(), Some("ERROR"));
    assert_eq!(missing[0][1].as_str(), Some("request not found"));

    // Simulate worker recording a response in net._http_response.
    s.simple_query(&format!(
        "INSERT INTO net._http_response (id, status_code, content_type, headers, content, timed_out, error_msg) \
         VALUES ({get_id}, 200, 'application/json', '{{\"x-ok\":\"1\"}}'::jsonb, '{{\"ok\":true}}', false, NULL)"
    ))
    .expect("insert response");
    let ok = first_rows(
        s.simple_query(&format!(
            "SELECT status, status_code, content_type, content FROM net.http_collect_response({get_id}, false)"
        ))
        .expect("collect ok"),
    );
    assert_eq!(ok[0][0].as_str(), Some("SUCCESS"));
    assert_eq!(ok[0][1], Datum::Int4(200));
    assert_eq!(ok[0][2].as_str(), Some("application/json"));
    assert_eq!(ok[0][3].as_str(), Some("{\"ok\":true}"));
}
