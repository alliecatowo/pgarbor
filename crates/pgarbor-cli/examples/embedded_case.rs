//! Test transport for the differential harness. Runs one case per process, without sockets.
//! This tests embedded SQL semantics; it does not test PostgreSQL wire framing or client behavior.
use std::collections::HashMap;
use std::cell::RefCell;
use std::io::{self, BufRead, Read, Write};
use std::rc::Rc;
use pgarbor::{CopyChannel, CopyDirection, Database, FormatCode, OpenOptions, Session, SessionOptions, StatementResult};
use pgarbor_common::{PgError, Result, SqlState};
use serde_json::{json, Value};

fn error(e: &PgError) -> Value {
    json!({"severity":e.severity.as_str(),"sqlstate":e.sqlstate.code(),"message":e.message,
        "detail":e.detail,"hint":e.hint,"position":e.position.map(|p|p.to_string()),
        "internal_position":e.internal_position.map(|p|p.to_string()),"internal_query":e.internal_query,"context":e.context,"schema_name":e.schema,
        "table_name":e.table,"column_name":e.column,"datatype_name":e.datatype,"constraint_name":e.constraint})
}
fn error_result(e: &PgError) -> Value {
    json!({"kind":"error","columns":[],"rows":[],"command_tag":null,"error":error(e),"param_type_oids":null})
}
/// The client side of COPY for one session. COPY TO STDOUT data is kept as the messages a client would
/// receive; COPY FROM STDIN is refused with CopyFail, as the reference transport does (cases carry no data).
#[derive(Default)]
struct CopyState { out: Option<CopyOut> }
struct CopyOut { binary: bool, chunks: Vec<Vec<u8>> }
struct ClientCopy(Rc<RefCell<CopyState>>);
impl CopyChannel for ClientCopy {
    fn start(&mut self, direction: CopyDirection, binary: bool, _columns: usize) -> Result<()> {
        self.0.borrow_mut().out=(direction==CopyDirection::To).then(||CopyOut{binary,chunks:Vec::new()});
        Ok(())
    }
    fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        Err(PgError::new(SqlState::QUERY_CANCELED,"COPY from stdin failed: pgarbor harness: COPY FROM STDIN data not supported"))
    }
    fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        let mut state=self.0.borrow_mut();
        let out=state.out.as_mut().ok_or_else(||PgError::internal("COPY data before the COPY started"))?;
        out.chunks.push(data.to_vec());
        Ok(())
    }
}
/// A session with its COPY endpoint.
struct Client { session: Session, copy: Rc<RefCell<CopyState>> }
impl Client {
    fn open(db: &Database, options: &SessionOptions) -> Result<Client> {
        let mut session=db.session("main",options.clone())?;
        let copy=Rc::new(RefCell::new(CopyState::default()));
        session.set_copy_channel(Some(Box::new(ClientCopy(copy.clone()))));
        Ok(Client{session,copy})
    }
}
fn hex(bytes: &[u8]) -> Value { json!({"hex":bytes.iter().map(|b|format!("{b:02x}")).collect::<String>()}) }
fn copy_result(out: CopyOut, tag: Option<&str>) -> Value {
    let rows:Vec<Value>=out.chunks.into_iter().map(|c| {
        let value=if out.binary {hex(&c)} else {match String::from_utf8(c) {Ok(text)=>json!(text),Err(e)=>hex(e.as_bytes())}};
        json!([value])
    }).collect();
    json!({"kind":"copy_out","columns":[],"rows":rows,"command_tag":tag,"error":null,"param_type_oids":null})
}
fn result(s: &Session, r: &StatementResult) -> Result<std::result::Result<Value,PgError>> {
    let mut v = json!({"kind":"command","columns":[],"rows":[],"command_tag":r.tag(),"error":null,"param_type_oids":null});
    match r {
        StatementResult::Empty => {v["kind"]=json!("empty");v["command_tag"]=Value::Null;},
        StatementResult::Command { .. } => {},
        StatementResult::Rows { columns, rows, .. } => {
            v["kind"]=json!("rows");
            v["columns"]=json!(columns.iter().map(|c|json!({"name":c.name,"type_oid":c.type_oid,"typmod":c.type_mod,"format":0,"table_oid":c.table_oid,"column_attnum":c.column_attnum})).collect::<Vec<_>>());
            let mut encoded = Vec::new();
            for row in rows {
                let mut values = Vec::new();
                if row.len()!=columns.len() {return Err(PgError::internal("row/descriptor width mismatch"));}
                for (c,value) in columns.iter().zip(row) {
                    let bytes=match s.encode_value(pgarbor_types_id(c.type_oid,c.type_mod),value,FormatCode::Text) {Ok(bytes)=>bytes,Err(e)=>return Ok(Err(e))};
                    values.push(match bytes {None=>Value::Null,Some(b)=>match String::from_utf8(b) {Ok(text)=>json!(text),Err(e)=>hex(e.as_bytes())}});
                }
                encoded.push(values);
            }
            v["rows"]=json!(encoded);
        }
    }
    Ok(Ok(v))
}
// TypeId is re-exported by pgarbor for embedded callers.
fn pgarbor_types_id(oid: u32, typmod: i32) -> pgarbor::TypeId { pgarbor::TypeId { oid, typmod } }
fn observation(client: &mut Client, index: usize, name: &str, kind: &str, sql: &str) -> Result<Value> {
    let start = std::time::Instant::now();
    let mut results=Vec::new();let mut bridge_error=None;
    let Client{session:s,copy}=client;
    let out=s.simple_query_raw_with(sql, |session, statement_result| {
        if let Some(out)=copy.borrow_mut().out.take() {results.push(copy_result(out,Some(statement_result.tag())));return Ok(());}
        match result(session,statement_result) {
            Ok(Ok(value)) => {results.push(value);Ok(())}
            Ok(Err(error)) => Err(error),
            Err(error) => {bridge_error=Some(error.clone());Err(error)}
        }
    });
    if let Some(error)=bridge_error {return Err(error);}
    // Command completion can still fail at commit after the encoder ran.
    results.truncate(out.statements.iter().map(|s| s.earlier.len()+1).sum());
    let mut notices=Vec::new();
    for statement in &out.statements {for n in &statement.notices {notices.push(error(n));}}
    for n in &out.error_notices {notices.push(error(n));}
    // A COPY that failed half way: the data sent so far, then the error.
    if let Some(out)=copy.borrow_mut().out.take() {results.push(copy_result(out,None));}
    if let Some(e)=&out.error {results.push(error_result(e));}
    Ok(json!({"index":index,"session":name,"kind":kind,"results":results,"notices":notices,"txn_status":(out.status.byte() as char).to_string(),"blocked_observed":null,"timed_out":false,"connection_lost":false,"harness_error":null,"elapsed_ms":start.elapsed().as_millis()}))
}
fn run(req: Value) -> Result<Value> {
    // The recorded cases come from a PostgreSQL that runs with autovacuum off (the harness's server
    // settings), where CREATE INDEX and the like leave the table's estimates alone.
    let db=Database::create("memory.pga",OpenOptions{settings:vec![("autovacuum".into(),"off".into())],..OpenOptions::in_memory()})?;
    let mut options=SessionOptions::default();
    if let Some(gucs)=req["gucs"].as_object() {for (k,v) in gucs {if let Some(v)=v.as_str(){options.startup_gucs.push((k.clone(),v.into()));}}}
    let mut setup=Vec::new();
    if let Some(sql)=req["setup"].as_str().filter(|s|!s.is_empty()) {let mut s=Client::open(&db,&options)?;setup.push(observation(&mut s,0,"setup","sql",sql)?);s.session.close();}
    let mut sessions=HashMap::<String,Client>::new();let mut steps=Vec::new();
    let input=req["steps"].as_array().ok_or_else(||PgError::internal("missing steps"))?;
    for (index,step) in input.iter().enumerate() {
        let name=step["session"].as_str().ok_or_else(||PgError::internal("missing session"))?;
        if !sessions.contains_key(name) {sessions.insert(name.into(),Client::open(&db,&options)?);}
        let s=sessions.get_mut(name).ok_or_else(||PgError::internal("missing live session"))?;
        let kind=step["kind"].as_str().ok_or_else(||PgError::internal("missing step kind"))?;
        if kind=="reconnect" {let replacement=Client::open(&db,&options)?; let old=std::mem::replace(s,replacement);old.session.close();steps.push(json!({"index":index,"session":name,"kind":kind,"results":[],"notices":[],"txn_status":"I"}));}
        else if kind=="sql" {steps.push(observation(s,index,name,kind,step["sql"].as_str().ok_or_else(||PgError::internal("missing SQL"))?)?);}
        else {return Err(PgError::unimplemented("CLI-10","embedded bridge step kind"));}
    }
    for (_,s) in sessions {s.session.close();}
    db.close()?;
    Ok(json!({"case_id":req["id"],"endpoint":"target","setup":setup,"steps":steps}))
}
fn main() {
    if std::env::args().any(|a| a == "--batch") {
        let stdin = io::stdin();
        let stdout = io::stdout();
        let mut out = stdout.lock();
        for line in stdin.lock().lines() {
            let line = match line {
                Ok(l) => l,
                Err(e) => {
                    let _ = writeln!(out, "{}", json!({"bridge_error": e.to_string()}));
                    let _ = out.flush();
                    break;
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            let response = match serde_json::from_str(&line) {
                Ok(req) => match run(req) {
                    Ok(t) => json!({"transcript": t}),
                    Err(e) => json!({"bridge_error": error(&e)}),
                },
                Err(e) => json!({"bridge_error": e.to_string()}),
            };
            if writeln!(out, "{response}").is_err() || out.flush().is_err() {
                break;
            }
        }
        return;
    }
    let mut input=String::new();
    let response=match io::stdin().take(16*1024*1024).read_to_string(&mut input) {
        Ok(_)=> match serde_json::from_str(&input) {Ok(req)=>match run(req) {Ok(t)=>json!({"transcript":t}),Err(e)=>json!({"bridge_error":error(&e)})},Err(e)=>json!({"bridge_error":e.to_string()})},
        Err(e)=>json!({"bridge_error":e.to_string()}),
    };
    println!("{response}");
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sql(session: &str, sql: &str) -> Value { json!({"kind":"sql","session":session,"sql":sql}) }
    fn errors(t: &Value) -> Vec<Value> {
        t["steps"].as_array().into_iter().flatten()
            .flat_map(|s| s["results"].as_array().cloned().unwrap_or_default())
            .filter(|r| r["kind"]=="error").collect()
    }

    #[test]
    fn unsupported_size_keeps_the_transcript_going() {
        let t = run(json!({"id":"t","steps":[
            sql("a","SET TIME ZONE 'Europe/London'"),
            sql("a","SELECT * FROM pg_get_multixact_members('1'::xid)"),
            sql("a","SET TIME ZONE 'UTC'"),
            sql("a","SELECT timestamptz '2001-07-01 12:00:00+00' AS utc")]}))
            .unwrap_or_else(|e| panic!("CAT-48 escaped as bridge_error: {e:?}"));
        let errs=errors(&t);
        assert_eq!(errs.len(),1,"{t}");
        assert_eq!(errs[0]["error"]["sqlstate"],"0A000","{t}");
        assert_eq!(errs[0]["error"]["detail"],"pgarbor-unimplemented: CAT-48","{t}");
        assert_eq!(t["steps"][3]["results"][0]["rows"],json!([["2001-07-01 12:00:00+00"]]),"{t}");
    }

    #[test]
    fn comment_only_input_returns_empty_response() {
        let t=run(json!({"id":"t","steps":[sql("a","-- comment")]})).unwrap();
        assert_eq!(t["steps"][0]["results"][0]["kind"],"empty");
    }

    #[test]
    fn unsupported_error_ends_simple_query_results() {
        let t=run(json!({"id":"t","steps":[sql("a",
            "SET TIME ZONE 'Europe/London'; SELECT 1 AS one; SELECT * FROM pg_get_multixact_members('1'::xid); SELECT 2 AS two")]}))
            .unwrap_or_else(|e| panic!("CAT-48 escaped as bridge_error: {e:?}"));
        let results=t["steps"][0]["results"].as_array().cloned().unwrap_or_default();
        let kinds:Vec<_>=results.iter().map(|r|r["kind"].clone()).collect();
        assert_eq!(kinds,vec![json!("command"),json!("rows"),json!("error")],"{t}");
        assert_eq!(results[2]["error"]["detail"],"pgarbor-unimplemented: CAT-48","{t}");
    }

    #[test]
    fn unsupported_error_skips_following_statement_and_prevents_commit() {
        let t=run(json!({"id":"t","setup":"CREATE TABLE marker(id int)","steps":[
            sql("a","SET TIME ZONE 'Europe/London'"),sql("a","BEGIN"),
            sql("a","SELECT * FROM pg_get_multixact_members('1'::xid); INSERT INTO marker VALUES (1)"),
            sql("a","COMMIT"),sql("a","SELECT count(*) AS n FROM marker")]}))
            .unwrap_or_else(|e| panic!("CAT-48 escaped as bridge_error: {e:?}"));
        assert_eq!(t["steps"][2]["txn_status"],"E","{t}");
        assert_eq!(t["steps"][2]["results"][0]["error"]["detail"],"pgarbor-unimplemented: CAT-48","{t}");
        assert_eq!(t["steps"][3]["results"][0]["command_tag"],"ROLLBACK","{t}");
        assert_eq!(t["steps"][4]["results"][0]["rows"],json!([["0"]]),"{t}");
    }

    #[test]
    fn copy_out_reports_one_message_per_row_and_keeps_partial_output() {
        let t=run(json!({"id":"t","steps":[
            sql("a","COPY (VALUES (1,'a'),(2,NULL)) TO STDOUT (HEADER)"),
            sql("a","COPY (SELECT 1/(3-x) FROM generate_series(1,3) x) TO STDOUT"),
            sql("a","CREATE TABLE t(a int); COPY t FROM STDIN")]})).unwrap();
        let first=&t["steps"][0]["results"][0];
        assert_eq!(first["kind"],"copy_out","{t}");
        assert_eq!(first["command_tag"],"COPY 2","{t}");
        assert_eq!(first["rows"],json!([["column1\tcolumn2\n"],["1\ta\n"],["2\t\\N\n"]]),"{t}");
        let failed=t["steps"][1]["results"].as_array().cloned().unwrap_or_default();
        assert_eq!(failed.len(),2,"{t}");
        assert_eq!(failed[0]["command_tag"],Value::Null,"{t}");
        assert_eq!(failed[1]["error"]["sqlstate"],"22012","{t}");
        assert_eq!(t["steps"][2]["results"][1]["error"]["sqlstate"],"57014","{t}");
    }

    #[test]
    fn malformed_request_is_still_a_bridge_error() {
        assert!(run(json!({"id":"t"})).is_err());
        assert!(run(json!({"id":"t","steps":[{"kind":"sql","session":"a"}]})).is_err());
        assert!(run(json!({"id":"t","steps":[{"kind":"copy","session":"a"}]})).is_err());
    }

    #[test]
    fn timed_query_records_work_in_its_own_step() {
        let transcript = run(json!({
            "id": "elapsed",
            "steps": [sql("a", "SELECT pg_sleep(0.030)")]
        })).expect("run embedded query");
        let step = &transcript["steps"][0];
        assert_eq!(step["results"][0]["kind"], "rows");
        assert!(step["elapsed_ms"].as_u64().is_some_and(|ms| ms >= 25));
    }
}
