//! Index maintenance functions callable from SQL: `brin_summarize_new_values`, `brin_summarize_range`,
//! `brin_desummarize_range`, `gin_clean_pending_list` (brin.c, ginfast.c).
//!
//! `gin_clean_pending_list` reports the pages the list of an index with `fastupdate` on would take
//! (`entries::pending_pages`).
use std::rc::Rc;

use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::index_am::bool_option;
use pgarbor_catalog::model::{IndexMethod, RelKind};
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::Datum;

use super::brin::{self, Ranges};
use super::entries;
use crate::heap_space;
use crate::runtime::Executor;
use crate::tabledesc::{table_desc, TableDesc};

/// The functions of this module, by `pg_proc.proname`.
pub const NAMES: [&str; 4] =
    ["brin_summarize_new_values", "brin_summarize_range", "brin_desummarize_range", "gin_clean_pending_list"];

/// `BRIN_ALL_BLOCKRANGES`, also `InvalidBlockNumber`: every range without a summary.
const ALL_RANGES: u32 = u32::MAX;
/// `MaxBlockNumber`: the largest heap block that `brin_desummarize_range` takes.
const MAX_BLOCK: u32 = u32::MAX - 1;

/// Evaluate one of [`NAMES`]; `index` and `block` are its arguments.
pub fn call(ex: &mut Executor, name: &str, index: Oid, block: Option<i64>) -> Result<Datum> {
    match name {
        "brin_summarize_new_values" => summarize(ex, index, Ranges::New),
        "brin_summarize_range" => {
            let what = match block_number(block.ok_or_else(missing)?, ALL_RANGES)? {
                ALL_RANGES => Ranges::New,
                b => Ranges::Block(b),
            };
            summarize(ex, index, what)
        }
        "brin_desummarize_range" => {
            let block = block_number(block.ok_or_else(missing)?, MAX_BLOCK)?;
            if let Some((td, i)) = open(ex, index, IndexMethod::Brin)? {
                brin::desummarize(ex, &td.indexes[i], block)?;
            }
            Ok(Datum::Text(String::new()))
        }
        "gin_clean_pending_list" => {
            let Some((td, i)) = open(ex, index, IndexMethod::Gin)? else { return Ok(Datum::Int8(0)) };
            let idx = &td.indexes[i];
            if !bool_option(&idx.options, "fastupdate", true) {
                return Ok(Datum::Int8(0));
            }
            let from = heap_space::pending_from(&ex.cx, idx.oid)?;
            let pages = entries::pending_pages(ex, idx, from)?;
            let horizon = heap_space::flush_horizon(&ex.cx, td.oid)?;
            heap_space::set_pending_from(&mut ex.cx, idx.oid, horizon)?;
            Ok(Datum::Int8(i64::try_from(pages).unwrap_or(i64::MAX)))
        }
        _ => Err(PgError::internal(format!("{name} is not an index maintenance function"))),
    }
}

fn missing() -> PgError {
    PgError::internal("index maintenance function without a block number")
}

fn block_number(block: i64, max: u32) -> Result<u32> {
    u32::try_from(block).ok().filter(|b| *b <= max).ok_or_else(|| {
        PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, format!("block number out of range: {block}"))
    })
}

fn summarize(ex: &mut Executor, index: Oid, what: Ranges) -> Result<Datum> {
    let made = match open(ex, index, IndexMethod::Brin)? {
        // PG `brinsummarize`: index expressions run as the table owner.
        Some((td, i)) => crate::fk::as_owner(ex, td.oid, |ex| brin::summarize(ex, &td, &td.indexes[i], what))?,
        None => 0,
    };
    let made = i32::try_from(made).map_err(|_| PgError::internal("too many BRIN ranges"))?;
    Ok(Datum::Int4(made))
}

/// The table and position of index `oid`, which must use `method` and belong to the current user.
/// `None` when the index is not valid: it has no data to work on.
fn open(ex: &Executor, oid: Oid, method: IndexMethod) -> Result<Option<(Rc<TableDesc>, usize)>> {
    let se = ex.se();
    let snap = se.env.snapshot();
    let label = match method {
        IndexMethod::Gin => "a GIN index",
        _ => "a BRIN index",
    };
    let wrong = |name: &str, what: &str| {
        PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{name}\" is not {what}"))
    };
    let idx = match snap.class(oid) {
        Some(ClassRef::Index(i)) => snap.index(i),
        Some(ClassRef::SystemIndex(_)) => {
            let name = snap.class_identity(oid).map(|c| c.1.to_string()).unwrap_or_default();
            return Err(wrong(&name, label));
        }
        Some(_) => {
            let name = snap.class_identity(oid).map(|c| c.1.to_string()).unwrap_or_default();
            return Err(wrong(&name, "an index"));
        }
        None => None,
    };
    let idx = idx.ok_or_else(|| {
        PgError::new(SqlState::UNDEFINED_TABLE, format!("could not open relation with OID {oid}"))
    })?;
    let table = snap.relation(idx.table).ok_or_else(|| crate::error::relation_vanished(idx.table))?;
    if idx.method != method || table.kind == RelKind::PartitionedTable {
        return Err(wrong(&idx.name, label));
    }
    let user = se.env.current_user();
    if !RoleGraph::build(snap, se.env.database())?.has_privs_of_role(user, table.owner)? {
        return Err(pgarbor_catalog::errors::must_be_owner("index", &idx.name));
    }
    let td = table_desc(ex.cx, table.oid)?;
    let position = td.indexes.iter().position(|i| i.oid == oid);
    Ok(position.map(|i| (td, i)))
}
