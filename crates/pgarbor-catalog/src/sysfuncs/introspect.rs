//! Introspection helpers: sequence info, updatability, relation/database sizes, index access-method
//! properties, keywords, option parsing, input validation, partition trees. Lease CAT-49. PG sources:
//! `commands/sequence.c`, `utils/adt/dbsize.c`, `utils/adt/amutils.c`, `utils/adt/misc.c`
//! (`pg_get_keywords`, `pg_input_is_valid`), `utils/adt/regproc.c`, `foreign/foreign.c`
//! (`pg_options_to_table`), `catalog/partition.c`, `utils/adt/ruleutils.c` (`pg_get_sequence_data` is
//! 18's addition). Definition text lives in `deparse` (CAT-26) and is served by `info.rs` (CAT-46).
//!
//! | proc | behavior |
//! |---|---|
//! | `pg_sequence_parameters(oid)` | record `(start_value, minimum_value, maximum_value, increment, cycle_option, cache_size, data_type)` (`Int8`..., `Bool`, `Int8`, `Oid`) from `Sequence` |
//! | `pg_sequence_last_value(oid)`, `pg_get_sequence_data(oid)` | from `session.sequence_state` (NULL when never called) |
//! | `pg_relation_is_updatable(oid, bool)` / `pg_column_is_updatable(oid, int2, bool)` | bitmask of UPDATE 4 + INSERT 8 + DELETE 16: all for tables, the auto-updatability analysis for views, 0 otherwise; column variant needs UPDATE and DELETE |
//! | `pg_relation_filenode(oid)` | the relation's file node (its OID until rewritten), NULL without storage |
//! | `pg_relation_filepath(regclass)` | the path PostgreSQL would use for that filenode |
//! | `pg_filenode_relation(oid, oid)` | the relation with that filenode in that tablespace, else NULL |
//! | `aclcontains`, `aclitemeq`, `hash_aclitem` | over parsed items; `aclinsert`/`aclremove` raise 0A000 as in PostgreSQL |
//! | `pg_relation_size` and the other size functions | implemented by the executor (`pgarbor-exec/src/relsize.rs`) |
//! | `pg_tablespace_location(oid)` | empty string for pg_default/pg_global, `pg_tblspc/<oid>` for the others |
//! | `pg_indexam_has_property(oid, text)`, `pg_index_has_property(regclass, text)`, `pg_index_column_has_property(regclass, int, text)`, `_pg_index_position(oid, int)` | the properties of PG `amutils.c` for every index method (`am_traits`); a user access method has those of its handler; unknown property -> NULL |
//! | `pg_get_keywords()` (SRF) | rows `(word text, catcode "char", barelabel bool, catdesc text, baredesc text)` from `contracts/reference/pg18/pg_keywords.csv` (embed with `include_str!`); order by word |
//! | `pg_options_to_table(text[])` (SRF) | rows `(option_name, option_value)` splitting `name=value`; value NULL when absent |
//! | `pg_collation_actual_version(oid)` | NULL for builtin collations |
//! | `pg_input_is_valid(text, text)`, `pg_input_error_info(text, text)` | parse the type name with `names::parse_type_string`, call `io::input`; `is_valid` -> bool; `error_info` -> record `(message, detail, hint, sql_error_code)` (all NULL when valid); type-name errors still raise |
//! | `_pg_truetypid(attribute record, type oid)`, `_pg_truetypmod(...)` | base type OID / typmod through domains (used by information_schema: arguments arrive as (atttypid, atttypmod)-derived values per `information_schema.sql`; implement `registry::base_type_and_typmod`) |
//! | `pg_partition_tree`, `pg_partition_ancestors`, `pg_partition_root` | over the partition edges; tables and indexes; empty / NULL unless the argument is partitioned or a partition |
//! | `pg_get_catalog_foreign_keys()` (SRF) | rows `(fktable regclass, fkcols text[], pktable regclass, pkcols text[], is_array, is_opt)` from `catalog_fk::CATALOG_FKS`, in PG's order |
use super::CatalogCallCtx;
use crate::acl::{acldefault, AclObject};
use crate::builtin::{DEFAULT_TABLESPACE, GLOBAL_TABLESPACE};
use crate::ddl::grant::PRIV_NAMES;
use crate::index_am;
use crate::model::{AclItem, IndexMethod};
use crate::env::CatalogEnv;
use crate::errors;
use crate::snapshot::build::parse_acl_item;
use pgarbor_types::extra_types::ACL_ROLE_OID;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::BuiltinProc;
use pgarbor_types::{io, names, registry, Array, Datum, IoCtx};

/// Scalar procs handled here.
// CONTRACT
pub const NAMES: &[&str] = &[
    "pg_sequence_parameters",
    "pg_sequence_last_value",
    "pg_get_sequence_data",
    "pg_relation_is_updatable",
    "pg_column_is_updatable",
    "pg_relation_filenode",
    "pg_relation_filepath",
    "pg_filenode_relation",
    "pg_tablespace_location",
    "pg_indexam_has_property",
    "pg_index_has_property",
    "pg_index_column_has_property",
    "amvalidate",
    "_pg_index_position",
    "pg_collation_actual_version",
    "pg_database_collation_actual_version",
    "pg_get_acl",
    "pg_input_is_valid",
    "pg_input_error_info",
    "_pg_truetypid",
    "_pg_truetypmod",
    "pg_partition_root",
    "pg_get_keywords",
    "pg_get_publication_tables",
    "pg_options_to_table",
    "pg_partition_tree",
    "pg_partition_ancestors",
    "pg_get_catalog_foreign_keys",
    "aclexplode",
    "makeaclitem",
    "acldefault",
    "aclcontains",
    "aclitemeq",
    "aclinsert",
    "aclremove",
    "hash_aclitem",
    "hash_aclitem_extended",
];

/// Set-returning procs among [`NAMES`].
// CONTRACT
pub const SET_NAMES: &[&str] = &[
    "pg_get_keywords",
    "pg_get_publication_tables",
    "pg_options_to_table",
    "pg_partition_tree",
    "pg_partition_ancestors",
    "pg_get_catalog_foreign_keys",
    "aclexplode",
];

/// Scalar dispatch on `proc.name` (module docs table).
// CONTRACT
pub fn call(ctx: &CatalogCallCtx, proc: &BuiltinProc, args: &[Datum]) -> Result<Datum> {
    match proc.name {
        "pg_sequence_parameters" => sequence_parameters(ctx, args),
        "pg_sequence_last_value" => sequence_last_value(ctx, args),
        "pg_get_sequence_data" => sequence_data(ctx, args),
        "pg_relation_is_updatable" => relation_is_updatable(ctx, args),
        "pg_column_is_updatable" => column_is_updatable(ctx, args),
        "pg_relation_filenode" => relation_filenode(ctx, args),
        "pg_relation_filepath" => relation_filepath(ctx, args),
        "pg_filenode_relation" => filenode_relation(ctx, args),
        "makeaclitem" => makeaclitem(ctx, args),
        "acldefault" => acldefault_fn(ctx, args),
        "aclcontains" => aclcontains(ctx, args),
        "aclitemeq" => {
            let (Some(a), Some(b)) = (acl_item_arg(ctx, args, 0)?, acl_item_arg(ctx, args, 1)?) else {
                return Ok(Datum::Null);
            };
            Ok(Datum::Bool(a == b))
        }
        "aclinsert" | "aclremove" => Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("{} is no longer supported", proc.name),
        )),
        "hash_aclitem" => hash_aclitem(ctx, args),
        "hash_aclitem_extended" => hash_aclitem_extended(ctx, args),
        "pg_tablespace_location" => tablespace_location(ctx, args),
        "pg_indexam_has_property" => indexam_has_property(ctx, args),
        "pg_index_has_property" => index_has_property(ctx, args),
        "pg_index_column_has_property" => index_column_has_property(ctx, args),
        "amvalidate" => match oid_arg(args, 0) {
            Some(opclass) => super::amvalidate::amvalidate(ctx, opclass).map(Datum::Bool),
            None => Ok(Datum::Null),
        },
        "_pg_index_position" => index_position(ctx, args),
        "pg_collation_actual_version" => collation_actual_version(ctx, args),
        "pg_database_collation_actual_version" => database_collation_actual_version(ctx, args),
        "pg_get_acl" => get_acl(ctx, args),
        "pg_input_is_valid" => input_is_valid(ctx, args),
        "pg_input_error_info" => input_error_info(ctx, args),
        "_pg_truetypid" => {
            true_type(ctx, args).map(|found| found.map_or(Datum::Null, |(oid, _)| Datum::Oid(oid)))
        }
        "_pg_truetypmod" => {
            true_type(ctx, args).map(|found| found.map_or(Datum::Null, |(_, typmod)| Datum::Int4(typmod)))
        }
        "pg_partition_root" => Ok(partition_member(ctx, args).map_or(Datum::Null, |rel| {
            let root = ctx.env.snapshot().attached_ancestors(rel).last().copied().unwrap_or(rel);
            Datum::Oid(root)
        })),
        other => Err(PgError::internal(format!("function {other} is not a scalar introspection function"))),
    }
}

/// Set-returning dispatch.
// CONTRACT
#[allow(unused_variables)]
pub fn call_set(ctx: &CatalogCallCtx, proc: &BuiltinProc, args: &[Datum]) -> Result<Vec<Datum>> {
    match proc.name {
        "pg_get_keywords" => keyword_rows(),
        "pg_get_publication_tables" => publication_table_rows(ctx, args),
        "pg_options_to_table" => options_rows(args),
        "aclexplode" => aclexplode_rows(ctx, args),
        "pg_partition_tree" => Ok(partition_member(ctx, args).map_or_else(Vec::new, |rel| partition_tree_rows(ctx, rel))),
        "pg_partition_ancestors" => Ok(partition_member(ctx, args).map_or_else(Vec::new, |rel| {
            std::iter::once(rel).chain(ctx.env.snapshot().attached_ancestors(rel)).map(Datum::Oid).collect()
        })),
        "pg_get_catalog_foreign_keys" => Ok(catalog_fk_rows()),
        other => Err(PgError::internal(format!("function {other} is not a set-returning introspection function"))),
    }
}

/// The argument, if it is a partitioned table or index, or a partition of one (PG
/// `check_rel_can_be_partition`).
fn partition_member(ctx: &CatalogCallCtx, args: &[Datum]) -> Option<Oid> {
    let snap = ctx.env.snapshot();
    let rel = oid_arg(args, 0)?;
    (snap.partition_parent(rel).is_some() || snap.is_partitioned(rel)).then_some(rel)
}

/// `pg_partition_tree` rows `(relid, parentrelid, isleaf, level)`: breadth first from `root`, the
/// partitions of one parent in OID order (PG `find_all_inheritors`).
fn partition_tree_rows(ctx: &CatalogCallCtx, root: Oid) -> Vec<Datum> {
    let snap = ctx.env.snapshot();
    let mut tree = vec![(root, snap.attached_ancestors(root).first().copied(), 0i32)];
    let mut next = 0;
    while let Some(&(parent, _, level)) = tree.get(next) {
        for child in snap.partition_children(parent) {
            if !tree.iter().any(|(rel, ..)| *rel == child) {
                tree.push((child, Some(parent), level.saturating_add(1)));
            }
        }
        next += 1;
    }
    tree.into_iter()
        .map(|(rel, parent, level)| {
            Datum::record(vec![
                Datum::Oid(rel),
                parent.map_or(Datum::Null, Datum::Oid),
                Datum::Bool(!snap.is_partitioned(rel)),
                Datum::Int4(level),
            ])
        })
        .collect()
}

// ---------------------------------------------------------------- constants

/// `DEFAULT_COLLATION_OID` (pg_collation `default`).
const DEFAULT_COLLATION_OID: Oid = 100;
/// `pg_relation_is_updatable` bits: UPDATE (4) | INSERT (8) | DELETE (16).
const UPDATABLE_BITS: i32 = 4 | 8 | 16;
/// Keyword table exported by `pgarbor-pgdata` (verified in sync with PG 18.7 reference).
const KEYWORDS_CSV: &str = pgarbor_pgdata::PG_KEYWORDS_CSV;

// ---------------------------------------------------------------- argument helpers

fn oid_arg(args: &[Datum], i: usize) -> Option<Oid> {
    args.get(i).and_then(Datum::as_oid)
}

fn text_arg(args: &[Datum], i: usize) -> Option<&str> {
    args.get(i).and_then(Datum::as_str)
}

// ---------------------------------------------------------------- sequences

fn sequence_parameters(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let Some(oid) = oid_arg(args, 0) else {
        return Ok(Datum::Null);
    };
    let Some(seq) = ctx.env.snapshot().sequence(oid) else {
        return Err(errors::cache_lookup_failed("sequence", oid));
    };
    Ok(Datum::record(vec![
        Datum::Int8(seq.start),
        Datum::Int8(seq.min),
        Datum::Int8(seq.max),
        Datum::Int8(seq.increment),
        Datum::Bool(seq.cycle),
        Datum::Int8(seq.cache),
        Datum::Oid(seq.type_oid),
    ]))
}

fn sequence_last_value(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let Some(oid) = oid_arg(args, 0) else {
        return Ok(Datum::Null);
    };
    if ctx.env.snapshot().sequence(oid).is_none() {
        return Ok(Datum::Null);
    }
    match ctx.session.sequence_state(oid)? {
        Some(state) => Ok(state.last_value.map_or(Datum::Null, Datum::Int8)),
        None => Ok(Datum::Null),
    }
}

/// `pg_get_sequence_data(oid)`: `(last_value bigint, is_called boolean)`; all NULL for a missing sequence.
fn sequence_data(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let Some(oid) = oid_arg(args, 0) else {
        return Ok(Datum::Null);
    };
    let Some(seq) = ctx.env.snapshot().sequence(oid) else {
        return Ok(Datum::record(vec![Datum::Null, Datum::Null]));
    };
    let (last, called) = match ctx.session.sequence_state(oid)? {
        // The stored value also survives `setval(s, n, false)` and RESTART (is_called = false).
        Some(state) => (state.stored_value, state.is_called),
        None => (seq.start, false),
    };
    Ok(Datum::record(vec![Datum::Int8(last), Datum::Bool(called)]))
}

// ---------------------------------------------------------------- updatability

fn relation_is_updatable(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let Some(oid) = oid_arg(args, 0) else {
        return Ok(Datum::Null);
    };
    let include_triggers = args.get(1).and_then(Datum::as_bool).unwrap_or(false);
    let Some((_, _, kind)) = ctx.env.snapshot().class_identity(oid) else {
        return Ok(Datum::Int4(0));
    };
    // Tables accept every DML; views are analyzed; matviews, indexes, sequences accept none.
    let bits = match kind.as_char() {
        b'r' | b'p' => UPDATABLE_BITS,
        b'v' => ctx.session.view_updatable_events(oid, include_triggers, None)?,
        _ => 0,
    };
    Ok(Datum::Int4(bits))
}

fn column_is_updatable(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(oid), Some(attnum)) = (oid_arg(args, 0), args.get(1).and_then(Datum::as_i16)) else {
        return Ok(Datum::Null);
    };
    let include_triggers = args.get(2).and_then(Datum::as_bool).unwrap_or(false);
    let snap = ctx.env.snapshot();
    let Some((_, _, kind)) = snap.class_identity(oid) else {
        return Ok(Datum::Bool(false));
    };
    let visible = snap.relation(oid).and_then(|rel| rel.column(attnum)).is_some_and(|col| col.is_visible());
    // A column is updatable when rows can be both updated and deleted through it.
    const REQUIRED: i32 = (1 << 2) | (1 << 4);
    let events = match kind.as_char() {
        b'r' | b'p' => UPDATABLE_BITS,
        b'v' if visible => ctx.session.view_updatable_events(oid, include_triggers, Some(attnum))?,
        _ => 0,
    };
    Ok(Datum::Bool(visible && events & REQUIRED == REQUIRED))
}

// ---------------------------------------------------------------- filenodes and sizes

fn relation_filenode(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let Some(oid) = oid_arg(args, 0) else {
        return Ok(Datum::Null);
    };
    let Some((_, _, kind)) = ctx.env.snapshot().class_identity(oid) else {
        return Ok(Datum::Null);
    };
    if kind.has_storage() {
        Ok(Datum::Oid(ctx.env.snapshot().filenode_of(oid)))
    } else {
        Ok(Datum::Null)
    }
}

/// `pg_filenode_relation(tablespace, filenode)`: the inverse of [`relation_filenode`]. Tablespace 0 is
/// the database's own; the shared catalogs are found only in `pg_global`.
fn filenode_relation(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(tablespace), Some(filenode)) = (oid_arg(args, 0), oid_arg(args, 1)) else {
        return Ok(Datum::Null);
    };
    let snap = ctx.env.snapshot();
    let tablespace = if tablespace == 0 { snap.default_tablespace_of(ctx.env.database()) } else { tablespace };
    // A rewritten object is found by the file node it got; its OID names no file any more.
    let rewritten = || {
        snap.user_relations().find_map(|r| {
            if r.filenode == filenode {
                return Some(r.oid);
            }
            snap.indexes_of(r.oid).iter().find(|i| i.filenode == filenode).map(|i| i.oid)
        })
    };
    let first = snap.filenode_of(filenode) == filenode
        && snap.class_identity(filenode).is_some_and(|(_, _, kind)| kind.has_storage());
    let owner = if first { Some(filenode) } else { rewritten().filter(|_| filenode != 0) };
    // Temporary relations are not found by file node (`RelidByFilenode` skips them).
    let temp = |oid: Oid| match snap.relation(oid) {
        Some(r) => r.persistence == crate::model::Persistence::Temp,
        None => snap.index(oid).and_then(|i| snap.relation(i.table)).is_some_and(|t| t.persistence == crate::model::Persistence::Temp),
    };
    Ok(match owner {
        Some(oid) if tablespace == relation_tablespace(ctx.env, oid) && !temp(oid) => Datum::Oid(oid),
        _ => Datum::Null,
    })
}

/// The tablespace that holds the relation or index `oid`.
fn relation_tablespace(env: &CatalogEnv, oid: Oid) -> Oid {
    let snap = env.snapshot();
    if crate::builtin::is_shared_relation(oid) {
        return GLOBAL_TABLESPACE;
    }
    let index = || snap.index(oid).or_else(|| snap.toast_indexes().find(|i| i.oid == oid)).map(|i| i.tablespace);
    match snap.relation(oid).map(|r| r.tablespace).or_else(index) {
        Some(tablespace) if tablespace != 0 => tablespace,
        _ => snap.default_tablespace_of(env.database()),
    }
}

/// `pg_relation_filepath`: where PostgreSQL keeps a relation with that filenode (PG `GetRelationPath`).
fn relation_filepath(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let Datum::Oid(filenode) = relation_filenode(ctx, args)? else { return Ok(Datum::Null) };
    // The relation is found by its OID: after a REINDEX its filenode no longer names it.
    let Some(oid) = oid_arg(args, 0) else { return Ok(Datum::Null) };
    let snap = ctx.env.snapshot();
    let database = ctx.env.database();
    let namespace = snap.class_identity(oid).map_or(0, |(namespace, _, _)| namespace);
    // The files of temporary relations carry the number of the session, as its schema `pg_temp_N` does.
    let session = snap.namespace(namespace).and_then(|n| n.name.strip_prefix("pg_temp_"));
    let file = session.map_or_else(|| filenode.to_string(), |n| format!("t{n}_{filenode}"));
    Ok(Datum::text(match relation_tablespace(ctx.env, oid) {
        GLOBAL_TABLESPACE => format!("global/{file}"),
        DEFAULT_TABLESPACE => format!("base/{database}/{file}"),
        space => format!("pg_tblspc/{space}/PG_18_202506291/{database}/{file}"),
    }))
}

fn tablespace_location(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let Some(oid) = oid_arg(args, 0) else {
        return Ok(Datum::Null);
    };
    // Zero means the database's default tablespace.
    let snap = ctx.env.snapshot();
    let oid = if oid == 0 { snap.default_tablespace_of(ctx.env.database()) } else { oid };
    if oid == DEFAULT_TABLESPACE || oid == GLOBAL_TABLESPACE {
        return Ok(Datum::text(""));
    }
    // PG shows an in-place tablespace by its path in the data directory.
    if snap.tablespace(oid).is_some() {
        return Ok(Datum::text(format!("pg_tblspc/{oid}")));
    }
    Err(PgError::new(
        SqlState::UNDEFINED_FILE,
        format!("could not stat file \"pg_tblspc/{oid}\": No such file or directory"),
    ))
}

// ---------------------------------------------------------------- index access method properties

/// What an index access method can do (the fields of PG `IndexAmRoutine` that properties report).
#[derive(Default)]
struct AmTraits {
    order: bool,
    order_by_op: bool,
    backward: bool,
    unique: bool,
    multi_col: bool,
    search_array: bool,
    search_nulls: bool,
    clusterable: bool,
    include: bool,
    /// Has `amgettuple`: plain index scans and exclusion constraints.
    tuples: bool,
}

/// The traits of a builtin method. A user access method has those of its handler.
fn am_traits(method: IndexMethod) -> AmTraits {
    let none = AmTraits::default();
    match method {
        IndexMethod::Btree => AmTraits {
            order: true,
            order_by_op: false,
            backward: true,
            unique: true,
            multi_col: true,
            search_array: true,
            search_nulls: true,
            clusterable: true,
            include: true,
            tuples: true,
        },
        IndexMethod::Hash => AmTraits { backward: true, tuples: true, ..none },
        IndexMethod::Gist => AmTraits {
            order_by_op: true,
            multi_col: true,
            search_nulls: true,
            clusterable: true,
            include: true,
            tuples: true,
            ..none
        },
        IndexMethod::Gin => AmTraits { multi_col: true, ..none },
        IndexMethod::SpGist => AmTraits { order_by_op: true, search_nulls: true, include: true, tuples: true, ..none },
        IndexMethod::Brin => AmTraits { multi_col: true, search_nulls: true, ..none },
    }
}

fn vector_am_traits() -> AmTraits {
    AmTraits {
        order: false,
        order_by_op: true,
        backward: false,
        unique: false,
        multi_col: false,
        search_array: false,
        search_nulls: false,
        clusterable: false,
        include: false,
        tuples: true,
    }
}

/// AM-wide properties (`pg_indexam_has_property`).
fn am_property(method: IndexMethod, vector_am: Option<index_am::VectorAm>, prop: &str) -> Option<bool> {
    let am = if vector_am.is_some() { vector_am_traits() } else { am_traits(method) };
    match prop {
        "can_order" => Some(am.order),
        "can_unique" => Some(am.unique),
        "can_multi_col" => Some(am.multi_col),
        "can_exclude" => Some(am.tuples),
        "can_include" => Some(am.include),
        _ => None,
    }
}

/// Index-wide properties (`pg_index_has_property`).
fn index_wide_property(method: IndexMethod, vector_am: Option<index_am::VectorAm>, prop: &str) -> Option<bool> {
    let am = if vector_am.is_some() { vector_am_traits() } else { am_traits(method) };
    match prop {
        "clusterable" => Some(am.clusterable),
        "index_scan" => Some(am.tuples),
        "bitmap_scan" => Some(vector_am.is_none()),
        "backward_scan" => Some(am.backward),
        _ => None,
    }
}

/// One index attribute as the column properties see it.
#[derive(Clone, Copy)]
struct KeyPart {
    /// 1-based position in the index.
    position: usize,
    /// Operator class of a key column; `None` for INCLUDE columns.
    opclass: Option<Oid>,
    descending: bool,
    nulls_first: bool,
}

/// Column properties (`pg_index_column_has_property`), PG `amutils.c` with the `amproperty` and
/// `amcanreturn` functions of the methods.
fn column_property(
    env: &CatalogEnv,
    method: IndexMethod,
    vector_am: Option<index_am::VectorAm>,
    part: KeyPart,
    prop: &str,
) -> Option<bool> {
    let am = if vector_am.is_some() { vector_am_traits() } else { am_traits(method) };
    let of_key = |value: bool| part.opclass.map(|_| value);
    match prop {
        "asc" => of_key(am.order && !part.descending),
        "desc" => of_key(am.order && part.descending),
        "nulls_first" => of_key(am.order && part.nulls_first),
        "nulls_last" => of_key(am.order && !part.nulls_first),
        "orderable" => Some(am.order && part.opclass.is_some()),
        "distance_orderable" if vector_am.is_some() => part.opclass.map(|class| {
            let (Some(family), Some(input)) =
                (index_am::opclass_family(env, class), index_am::opclass_input_type(env, class))
            else {
                return false;
            };
            env.family_operators(family)
                .iter()
                .any(|o| o.purpose == b'o' && (o.lefttype == input || o.righttype == input))
        }),
        "distance_orderable" if am.order_by_op => part.opclass.map(|class| distance_orderable(env, method, class)),
        "distance_orderable" => Some(false),
        "returnable" if vector_am.is_some() => Some(false),
        "returnable" => index_am::returnable(env, method, part.position, part.opclass),
        "search_array" => of_key(am.search_array),
        "search_nulls" => of_key(am.search_nulls),
        _ => None,
    }
}

const GIST_DISTANCE: i16 = 8;

/// Whether an index column can return its rows by distance: a GiST class needs the distance function,
/// an SP-GiST family an ordering operator on the input type.
fn distance_orderable(env: &CatalogEnv, method: IndexMethod, opclass: Oid) -> bool {
    if method == IndexMethod::Gist {
        return index_am::support_proc(env, opclass, GIST_DISTANCE).is_some();
    }
    let (Some(family), Some(input)) = (index_am::opclass_family(env, opclass), index_am::opclass_input_type(env, opclass)) else {
        return false;
    };
    env.family_operators(family).iter().any(|o| o.purpose == b'o' && (o.lefttype == input || o.righttype == input))
}

/// Method behind an index OID; `None` when the OID is not an index. System indexes carry no
/// `pg_index` row here and are treated as btree.
fn index_method(ctx: &CatalogCallCtx, oid: Oid) -> Option<IndexMethod> {
    let snap = ctx.env.snapshot();
    let (_, _, kind) = snap.class_identity(oid)?;
    if !matches!(kind.as_char(), b'i' | b'I') {
        return None;
    }
    Some(snap.index(oid).map_or(IndexMethod::Btree, |idx| idx.method))
}

fn property_result(value: Option<bool>) -> Result<Datum> {
    Ok(value.map_or(Datum::Null, Datum::Bool))
}

/// Property names are matched without regard to case.
fn property_arg(args: &[Datum], i: usize) -> Option<String> {
    text_arg(args, i).map(str::to_ascii_lowercase)
}

fn indexam_has_property(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(am), Some(prop)) = (oid_arg(args, 0), property_arg(args, 1)) else {
        return Ok(Datum::Null);
    };
    let vector_am = index_am::vector_am_of(ctx.env, am);
    property_result(index_am::method_of(ctx.env, am).and_then(|method| am_property(method, vector_am, &prop)))
}

fn index_has_property(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(oid), Some(prop)) = (oid_arg(args, 0), property_arg(args, 1)) else {
        return Ok(Datum::Null);
    };
    let vector_am = ctx
        .env
        .snapshot()
        .index(oid)
        .and_then(|idx| index_am::vector_am_of(ctx.env, idx.user_am));
    property_result(index_method(ctx, oid).and_then(|method| index_wide_property(method, vector_am, &prop)))
}

fn index_column_has_property(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(oid), Some(colno), Some(prop)) =
        (oid_arg(args, 0), args.get(1).and_then(Datum::as_i32), property_arg(args, 2))
    else {
        return Ok(Datum::Null);
    };
    let Some(method) = index_method(ctx, oid) else {
        return Ok(Datum::Null);
    };
    // System indexes have no `pg_index` row, so their column properties are unknown (NULL).
    let Some(idx) = ctx.env.snapshot().index(oid) else {
        return Ok(Datum::Null);
    };
    let vector_am = index_am::vector_am_of(ctx.env, idx.user_am);
    let Some((position, key)) =
        usize::try_from(colno).ok().and_then(|n| Some((n, idx.keys.get(n.checked_sub(1)?)?)))
    else {
        return Ok(Datum::Null);
    };
    let part = KeyPart {
        position,
        opclass: (position <= idx.n_key_columns as usize).then_some(key.opclass),
        descending: key.descending,
        nulls_first: key.nulls_first,
    };
    property_result(column_property(ctx.env, method, vector_am, part, &prop))
}

/// `_pg_index_position(index oid, attnum)`: 1-based position of the attnum in `indkey`, NULL if absent.
fn index_position(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(oid), Some(attnum)) = (oid_arg(args, 0), args.get(1).and_then(Datum::as_i16)) else {
        return Ok(Datum::Null);
    };
    let Some(idx) = ctx.env.snapshot().index(oid) else {
        return Ok(Datum::Null);
    };
    match idx.keys.iter().position(|key| key.column == Some(attnum)) {
        Some(pos) => Ok(Datum::Int4((pos + 1) as i32)),
        None => Ok(Datum::Null),
    }
}

// ---------------------------------------------------------------- collations

/// `pg_collation_actual_version(oid)`: the version the collation's provider reports now (the same
/// value CREATE COLLATION records). Builtin collations report NULL. Unknown OIDs raise 42704.
fn collation_actual_version(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let Some(oid) = oid_arg(args, 0) else {
        return Ok(Datum::Null);
    };
    if oid == DEFAULT_COLLATION_OID || crate::builtin::builtin_collation(oid).is_some() {
        return Ok(Datum::Null);
    }
    match ctx.env.collation_info(oid) {
        Some(c) => {
            let version = crate::ddl::locale::actual_collation_version(c.provider, c.collate.as_deref(), c.locale.as_deref());
            Ok(version.map_or(Datum::Null, Datum::Text))
        }
        None => Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("collation with OID {oid} does not exist"))),
    }
}

/// `pg_database_collation_actual_version(oid)`: what the database's collation provider reports now.
fn database_collation_actual_version(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let Some(oid) = oid_arg(args, 0) else {
        return Ok(Datum::Null);
    };
    let Some(db) = ctx.env.snapshot().database(oid) else {
        return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("database with OID {oid} does not exist")));
    };
    let locale = db.locale.as_deref();
    let version = crate::ddl::locale::actual_collation_version(db.locale_provider, Some(&db.collate), locale);
    Ok(version.map_or(Datum::Null, Datum::Text))
}

#[path = "introspect_acl.rs"]
mod introspect_acl;
pub(crate) use introspect_acl::acl_from_datum;
use introspect_acl::{
    acl_item_arg, aclcontains, acldefault_fn, aclexplode_rows, catalog_fk_rows, get_acl,
    hash_aclitem, hash_aclitem_extended, input_error_info, input_is_valid, keyword_rows,
    makeaclitem, options_rows, publication_table_rows, true_type,
};
