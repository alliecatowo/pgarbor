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

// ---------------------------------------------------------------- ACLs

/// `pg_get_acl(classid, objid, objsubid)`: the ACL column of the object's catalog row; NULL for an
/// unpinned address, a missing object, or a catalog without ACLs.
fn get_acl(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(class), Some(object)) = (oid_arg(args, 0), oid_arg(args, 1)) else {
        return Ok(Datum::Null);
    };
    let sub = args.get(2).and_then(Datum::as_i32).unwrap_or(0);
    if class == 0 || object == 0 {
        return Ok(Datum::Null);
    }
    let (relation, key, column) = match class {
        1259 if sub != 0 => (1249, "attrelid", "attacl"),
        1259 => (1259, "oid", "relacl"),
        1255 => (1255, "oid", "proacl"),
        1247 => (1247, "oid", "typacl"),
        2615 => (2615, "oid", "nspacl"),
        1262 => (1262, "oid", "datacl"),
        2612 => (2612, "oid", "lanacl"),
        // Large objects are addressed by the data catalog; their ACL is in the metadata one.
        2613 => (2995, "oid", "lomacl"),
        1213 => (1213, "oid", "spcacl"),
        2328 => (2328, "oid", "fdwacl"),
        1417 => (1417, "oid", "srvacl"),
        826 => (826, "oid", "defaclacl"),
        6243 => (6243, "oid", "paracl"),
        _ if crate::vrel::lookup(class).is_some() => return Ok(Datum::Null),
        _ => return Err(PgError::internal(format!("unrecognized class ID: {class}"))),
    };
    let Some(rel) = crate::vrel::lookup(relation) else {
        return Ok(Datum::Null);
    };
    let schema = rel.schema()?;
    let position = |name: &str| schema.columns.iter().position(|c| c.name == name);
    let (Some(key), Some(column), attnum) = (position(key), position(column), position("attnum")) else {
        return Err(PgError::internal(format!("catalog {relation} lacks its ACL columns")));
    };
    let scan = crate::vrel::ScanContext { env: ctx.env, session: ctx.session, io_config: ctx.io_config };
    let rows = crate::vrel::scan(&scan, relation, &crate::vrel::ScanRequest::all())?;
    let row = rows.iter().find(|row| {
        row.get(key).and_then(Datum::as_oid) == Some(object)
            && (relation != 1249 || attnum.and_then(|i| row.get(i)).and_then(Datum::as_i16).map(i32::from) == Some(sub))
    });
    Ok(row.and_then(|row| row.get(column).cloned()).unwrap_or(Datum::Null))
}

// ---------------------------------------------------------------- input validation

/// `Ok(None)` when `value` is valid input for the type, `Ok(Some(err))` with the input error otherwise.
/// Type-name errors and resource / internal / unsupported-feature errors are raised.
fn input_error(ctx: &CatalogCallCtx, value: &str, type_name: &str) -> Result<Option<PgError>> {
    let ty = names::parse_type_string(ctx.env, type_name)?;
    let mut io_ctx = IoCtx::new(ctx.env, ctx.io_config);
    io_ctx.now = ctx.session.transaction_timestamp();
    match io::input(&io_ctx, ty, value) {
        Ok(_) => Ok(None),
        Err(err) if (is_hard_error(&err) && !is_soft_tsquery_limit(ty, &err)) || is_hard_name_error(ty, &err) => Err(err),
        Err(err) if pgarbor_types::native_io::reports_hard(&err) => Err(err),
        Err(err) => Ok(Some(err)),
    }
}

fn is_hard_error(err: &PgError) -> bool {
    matches!(err.sqlstate.class(), "XX" | "53" | "54" | "57" | "58" | "0A")
}

/// `tsquery` input reports its operator-stack limit softly (PostgreSQL 18.7, `pushOpStack` with
/// `escontext`), although the class 54 limit would otherwise be hard.
fn is_soft_tsquery_limit(ty: pgarbor_types::TypeId, err: &PgError) -> bool {
    ty.oid == pgarbor_types::oids::TSQUERY
        && err.sqlstate == SqlState::PROGRAM_LIMIT_EXCEEDED
        && err.message == "tsquery is too complex"
}

/// PostgreSQL's `reg*` input functions report only some failures softly. The type-name grammar, type
/// modifiers and over-long qualified names raise even here; a blank or `SETOF` name is the soft one.
fn is_hard_name_error(ty: pgarbor_types::TypeId, err: &PgError) -> bool {
    use pgarbor_types::oids;
    let reads_names = matches!(
        ty.oid,
        oids::REGTYPE
            | oids::REGPROC
            | oids::REGPROCEDURE
            | oids::REGOPER
            | oids::REGOPERATOR
            | oids::REGCLASS
            | oids::REGCOLLATION
    );
    reads_names
        && (err.sqlstate == SqlState::SYNTAX_ERROR && !err.message.starts_with("invalid type name")
            || err.sqlstate == SqlState::INVALID_PARAMETER_VALUE)
}

fn input_is_valid(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(value), Some(type_name)) = (text_arg(args, 0), text_arg(args, 1)) else {
        return Ok(Datum::Null);
    };
    Ok(Datum::Bool(input_error(ctx, value, type_name)?.is_none()))
}

fn input_error_info(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(value), Some(type_name)) = (text_arg(args, 0), text_arg(args, 1)) else {
        return Ok(Datum::Null);
    };
    let fields = match input_error(ctx, value, type_name)? {
        None => vec![Datum::Null, Datum::Null, Datum::Null, Datum::Null],
        Some(err) => vec![
            Datum::Text(err.message.clone()),
            err.detail.clone().map_or(Datum::Null, Datum::Text),
            err.hint.clone().map_or(Datum::Null, Datum::Text),
            Datum::text(err.sqlstate.code()),
        ],
    };
    Ok(Datum::record(fields))
}

// ---------------------------------------------------------------- information_schema helpers

/// `_pg_truetypid(pg_attribute, pg_type)` / `_pg_truetypmod(...)`: base type and typmod of an attribute,
/// following domains through the type environment. The attribute row carries `atttypid` at position 2
/// and `atttypmod` at position 5 (pg_attribute column order); the type row is not needed because
/// `registry::base_type_and_typmod` follows domains itself. `None` for NULL input.
fn true_type(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Option<(Oid, i32)>> {
    if args.iter().take(2).any(Datum::is_null) {
        return Ok(None);
    }
    let Some(Datum::Record(attr)) = args.first() else {
        return Err(PgError::internal("_pg_truetypid: first argument must be a pg_attribute row"));
    };
    let atttypid = attr
        .get(2)
        .and_then(Datum::as_oid)
        .ok_or_else(|| PgError::internal("_pg_truetypid: pg_attribute row lacks atttypid"))?;
    let atttypmod = attr
        .get(5)
        .and_then(Datum::as_i32)
        .ok_or_else(|| PgError::internal("_pg_truetypmod: pg_attribute row lacks atttypmod"))?;
    Ok(Some(registry::base_type_and_typmod(ctx.env, atttypid, atttypmod)))
}

// ---------------------------------------------------------------- set-returning helpers

/// `pg_get_keywords()`: one row per keyword, ordered by word, from the PG 18 keyword table.
fn keyword_rows() -> Result<Vec<Datum>> {
    let mut keywords: Vec<(&str, u8, bool, &str)> = Vec::new();
    for line in KEYWORDS_CSV.lines().skip(1) {
        if line.is_empty() {
            continue;
        }
        let mut cols = line.splitn(4, ',');
        let (Some(word), Some(catcode), Some(barelabel), Some(catdesc)) =
            (cols.next(), cols.next(), cols.next(), cols.next())
        else {
            return Err(PgError::internal(format!("malformed pg_keywords row: {line}")));
        };
        let code = match catcode.as_bytes() {
            [c] => *c,
            _ => return Err(PgError::internal(format!("malformed pg_keywords category: {line}"))),
        };
        let bare = match barelabel {
            "t" => true,
            "f" => false,
            _ => return Err(PgError::internal(format!("malformed pg_keywords barelabel: {line}"))),
        };
        keywords.push((word, code, bare, catdesc));
    }
    keywords.sort_by(|a, b| a.0.cmp(b.0));
    Ok(keywords
        .into_iter()
        .map(|(word, code, bare, catdesc)| {
            let baredesc = if bare { "can be bare label" } else { "requires AS" };
            Datum::record(vec![
                Datum::text(word),
                Datum::Char(code),
                Datum::Bool(bare),
                Datum::text(catdesc),
                Datum::text(baredesc),
            ])
        })
        .collect())
}

/// One item as an `aclitem` value holds it, with its roles as OIDs.
fn aclitem_text(item: &AclItem) -> String {
    item.to_text(&|oid| format!("{ACL_ROLE_OID}{oid}"))
}

/// `makeaclitem(grantee, grantor, privileges, is_grantable)`; the list is comma separated and
/// case-insensitive (PG `convert_any_priv_string`).
fn makeaclitem(_ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(grantee), Some(grantor), Some(list), Some(Datum::Bool(grantable))) =
        (oid_arg(args, 0), oid_arg(args, 1), text_arg(args, 2), args.get(3))
    else {
        return Ok(Datum::Null);
    };
    let mut privileges = 0u32;
    for chunk in list.split(',') {
        let word = chunk.trim_matches(|c: char| c.is_ascii_whitespace());
        let name = if word.eq_ignore_ascii_case("TEMPORARY") { "TEMP" } else { word };
        let Some(bit) = PRIV_NAMES.iter().position(|p| p.eq_ignore_ascii_case(name)) else {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("unrecognized privilege type: \"{word}\""),
            ));
        };
        privileges |= 1u32 << bit;
    }
    let grant_options = if *grantable { privileges } else { 0 };
    Ok(Datum::Text(aclitem_text(&AclItem { grantee, grantor, privileges, grant_options })))
}

/// `acldefault(objtype, owner)`: the built-in default ACL of an object kind.
fn acldefault_fn(_ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(kind), Some(owner)) = (args.first().filter(|d| !d.is_null()), oid_arg(args, 1)) else {
        return Ok(Datum::Null);
    };
    let code = match kind {
        Datum::Text(s) => s.chars().next().unwrap_or('\0'),
        Datum::Char(c) => char::from(*c),
        other => return Err(PgError::internal(format!("acldefault: expected \"char\", got {}", other.variant_name()))),
    };
    let kind = match code {
        'c' => AclObject::Column,
        'r' => AclObject::Table,
        's' => AclObject::Sequence,
        'd' => AclObject::Database,
        'f' => AclObject::Function,
        'l' => AclObject::Language,
        'n' => AclObject::Schema,
        't' => AclObject::Tablespace,
        'L' => AclObject::LargeObject,
        'T' => AclObject::Type,
        'F' => AclObject::ForeignDataWrapper,
        'S' => AclObject::ForeignServer,
        'p' => AclObject::Parameter,
        other => return Err(PgError::internal(format!("unrecognized object type abbreviation: {other}"))),
    };
    let items = acldefault(kind, owner)?.iter().map(|i| Datum::Text(aclitem_text(i))).collect();
    Ok(Datum::array(crate::vrel::rowbuild::acl_vector(items)))
}

/// The items of an `aclitem[]` argument (PG `check_acl`); `None` for a NULL argument.
fn acl_arg(ctx: &CatalogCallCtx, args: &[Datum], i: usize) -> Result<Option<Vec<AclItem>>> {
    args.get(i).map_or(Ok(None), |d| acl_from_datum(ctx.env, d))
}

/// The items of an `aclitem[]` value; `None` for NULL.
pub(crate) fn acl_from_datum(env: &CatalogEnv, value: &Datum) -> Result<Option<Vec<AclItem>>> {
    let arr = match value {
        Datum::Null => return Ok(None),
        Datum::Array(arr) => arr,
        other => return Err(PgError::internal(format!("expected aclitem[], got {}", other.variant_name()))),
    };
    if arr.ndims() != 1 {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "ACL arrays must be one-dimensional"));
    }
    if arr.items.iter().any(Datum::is_null) {
        return Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "ACL arrays must not contain null values"));
    }
    arr.items.iter().map(|d| acl_item(env, d)).collect::<Result<Vec<_>>>().map(Some)
}

fn acl_item_arg(ctx: &CatalogCallCtx, args: &[Datum], i: usize) -> Result<Option<AclItem>> {
    args.get(i).filter(|d| !d.is_null()).map(|d| acl_item(ctx.env, d)).transpose()
}

/// The item behind an `aclitem` value, which is kept in its output form.
fn acl_item(env: &CatalogEnv, d: &Datum) -> Result<AclItem> {
    let text =
        d.as_str().ok_or_else(|| PgError::internal(format!("expected aclitem, got {}", d.variant_name())))?;
    let role_oid = |name: &str| match name.strip_prefix(ACL_ROLE_OID) {
        Some(oid) => oid.parse().ok(),
        None => env.role_oid(name).ok(),
    };
    parse_acl_item(text, text, &role_oid)
}

/// `aclitem[] @> aclitem`: some item of the same grantee and grantor holds every privilege and grant option.
fn aclcontains(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(acl), Some(wanted)) = (acl_arg(ctx, args, 0)?, acl_item_arg(ctx, args, 1)?) else {
        return Ok(Datum::Null);
    };
    Ok(Datum::Bool(acl.iter().any(|have| {
        have.grantee == wanted.grantee
            && have.grantor == wanted.grantor
            && have.privileges & wanted.privileges == wanted.privileges
            && have.grant_options & wanted.grant_options == wanted.grant_options
    })))
}

/// `hash_aclitem(aclitem)`: the low 32 bits of privileges (grant options in the high half) + grantee + grantor.
fn hash_aclitem(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    Ok(acl_item_arg(ctx, args, 0)?.map_or(Datum::Null, |item| {
        Datum::Int4(item.privileges.wrapping_add(item.grantee).wrapping_add(item.grantor) as i32)
    }))
}

/// `hash_aclitem_extended(aclitem, seed)`: the sum of `hash_aclitem` widened to 64 bits; a zero seed
/// keeps the sum, any other seed hashes it (PG `hash_aclitem_extended`).
fn hash_aclitem_extended(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let Some(item) = acl_item_arg(ctx, args, 0)? else { return Ok(Datum::Null) };
    let Some(seed) = args.get(1).and_then(|d| d.as_i64()) else { return Ok(Datum::Null) };
    let sum = item.privileges.wrapping_add(item.grantee).wrapping_add(item.grantor) as u32;
    let hash = if seed == 0 { u64::from(sum) } else { pgarbor_types::compare::pg_hash_uint32_extended(sum, seed as u64)? };
    Ok(Datum::Int8(hash as i64))
}

/// `aclexplode(aclitem[])`: one row (grantor, grantee, privilege_type, is_grantable) per privilege
/// bit of each item, items in array order and privileges in ascending acl bit (PG `aclexplode`).
fn aclexplode_rows(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Vec<Datum>> {
    let mut rows = Vec::new();
    for item in acl_arg(ctx, args, 0)?.unwrap_or_default() {
        for (idx, name) in PRIV_NAMES.iter().enumerate() {
            let bit = 1u32 << idx;
            if item.privileges & bit != 0 {
                rows.push(Datum::record(vec![
                    Datum::Oid(item.grantor),
                    Datum::Oid(item.grantee),
                    Datum::text(*name),
                    Datum::Bool(item.grant_options & bit != 0),
                ]));
            }
        }
    }
    Ok(rows)
}

/// `pg_get_catalog_foreign_keys()`: one row per catalog foreign key, in the order of PG's table.
fn catalog_fk_rows() -> Vec<Datum> {
    let text_array = |cols: &[&str]| Datum::array(Array::from_vec(25, cols.iter().map(|c| Datum::text(*c)).collect()));
    super::catalog_fk::CATALOG_FKS
        .iter()
        .map(|fk| {
            Datum::record(vec![
                Datum::Oid(fk.fk_table),
                text_array(fk.fk_cols),
                Datum::Oid(fk.pk_table),
                text_array(fk.pk_cols),
                Datum::Bool(fk.is_array),
                Datum::Bool(fk.is_opt),
            ])
        })
        .collect()
}

/// `pg_options_to_table(text[])`: `name=value` elements split at the first `=`; a missing value is NULL.
/// NULL elements are skipped (PG `untransformRelOptions`).
fn publication_table_rows(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Vec<Datum>> {
    use crate::vrel::pg_publication::{filter_text, published_tables};
    let Some(Datum::Array(names)) = args.first() else { return Ok(Vec::new()) };
    let snap = ctx.env.snapshot();
    let publications = snap.publications();
    let mut wanted = Vec::with_capacity(names.items.len());
    for item in &names.items {
        let Datum::Text(name) = item else { continue };
        let found = publications.iter().find(|p| p.name == name.as_str()).copied().ok_or_else(|| {
            PgError::new(SqlState::UNDEFINED_OBJECT, format!("publication \"{name}\" does not exist"))
        })?;
        wanted.push(found);
    }
    Ok(published_tables(snap, &wanted)
        .into_iter()
        .map(|t| {
            let attnums = t.attnums();
            let attrs = if attnums.is_empty() { Datum::Null } else { crate::vrel::rowbuild::d::int2vector(&attnums) };
            Datum::record(vec![
                Datum::Oid(t.publication.oid),
                Datum::Oid(t.relation.oid),
                attrs,
                filter_text(ctx.env, t.member),
            ])
        })
        .collect())
}

fn options_rows(args: &[Datum]) -> Result<Vec<Datum>> {
    let arr = match args.first() {
        None | Some(Datum::Null) => return Ok(Vec::new()),
        Some(Datum::Array(arr)) => arr,
        Some(other) => {
            return Err(PgError::internal(format!(
                "pg_options_to_table: expected text[], got {}",
                other.variant_name()
            )))
        }
    };
    let mut rows = Vec::with_capacity(arr.items.len());
    for item in &arr.items {
        let text = match item {
            Datum::Null => continue,
            Datum::Text(s) => s.as_str(),
            other => {
                return Err(PgError::internal(format!(
                    "pg_options_to_table: expected text elements, got {}",
                    other.variant_name()
                )))
            }
        };
        rows.push(match text.split_once('=') {
            Some((name, value)) => Datum::record(vec![Datum::text(name), Datum::text(value)]),
            None => Datum::record(vec![Datum::text(text), Datum::Null]),
        });
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::CatalogEnv;
    use crate::session::NullSessionInfo;
    use crate::testing;
    use pgarbor_types::catalog_data::PROCS;
    use pgarbor_types::{oids, Array, IoConfig};

    fn proc_named(name: &str) -> &'static BuiltinProc {
        PROCS.iter().find(|p| p.name == name).expect("proc is in PROCS")
    }

    fn call_named(env: &CatalogEnv, name: &str, args: &[Datum]) -> Result<Datum> {
        let io_config = IoConfig::default();
        let ctx = CatalogCallCtx { env, session: &NullSessionInfo, io_config: &io_config };
        call(&ctx, proc_named(name), args)
    }

    #[test]
    fn catalog_foreign_keys_keep_pg_order() {
        let rows = catalog_fk_rows();
        assert_eq!(rows.len(), 219);
        // PG: first pg_proc.pronamespace => pg_namespace.oid, last pg_subscription_rel.srrelid => pg_class.oid.
        let Datum::Record(first) = &rows[0] else { panic!("expected a record") };
        assert!(matches!(first[0], Datum::Oid(1255)));
        assert!(matches!(first[2], Datum::Oid(2615)));
        let Datum::Record(last) = &rows[218] else { panic!("expected a record") };
        assert!(matches!(last[0], Datum::Oid(6102)));
        assert!(matches!(last[2], Datum::Oid(1259)));
    }

    #[test]
    fn keywords_have_pg_categories_sorted() {
        let rows = keyword_rows().expect("keyword table parses");
        assert_eq!(rows.len(), 494);
        let decimal = rows
            .iter()
            .find(|r| matches!(r, Datum::Record(f) if matches!(&f[0], Datum::Text(w) if w == "decimal")))
            .expect("decimal is a keyword");
        assert!(matches!(decimal, Datum::Record(f) if matches!(
            &f[..],
            [_, Datum::Char(b'C'), Datum::Bool(true), Datum::Text(d), Datum::Text(b)]
                if d == "unreserved (cannot be function or type name)" && b == "can be bare label"
        )));
    }

    #[test]
    fn options_split_name_and_value() {
        let arr = Datum::Array(Box::new(Array::from_vec(25, vec![Datum::text("a=1"), Datum::text("b")])));
        let rows = options_rows(&[arr]).expect("text[] input");
        assert_eq!(rows.len(), 2);
        assert!(matches!(&rows[0], Datum::Record(f) if matches!(
            &f[..], [Datum::Text(n), Datum::Text(v)] if n == "a" && v == "1"
        )));
        assert!(matches!(&rows[1], Datum::Record(f) if matches!(
            &f[..], [Datum::Text(n), Datum::Null] if n == "b"
        )));
    }

    #[test]
    fn aclexplode_lists_each_privilege_with_grant_option() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io_config = IoConfig::default();
        let ctx = CatalogCallCtx { env: &env, session: &NullSessionInfo, io_config: &io_config };
        let items = Datum::Array(Box::new(Array::from_vec(
            oids::ACLITEM,
            vec![Datum::text("=r*w/postgres")],
        )));
        let rows = call_set(&ctx, proc_named("aclexplode"), &[items])?;
        let bootstrap = 10;
        assert_eq!(rows.len(), 2);
        assert!(matches!(&rows[0], Datum::Record(f) if matches!(
            &f[..], [Datum::Oid(g), Datum::Oid(0), Datum::Text(p), Datum::Bool(true)]
                if *g == bootstrap && p == "SELECT"
        )));
        assert!(matches!(&rows[1], Datum::Record(f) if matches!(
            &f[..], [Datum::Oid(_), Datum::Oid(0), Datum::Text(p), Datum::Bool(false)] if p == "UPDATE"
        )));
        Ok(())
    }

    #[test]
    fn acl_containment_compares_grantor_and_grant_options() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let acl = |items: &[&str]| {
            Datum::array(Array::from_vec(oids::ACLITEM, items.iter().map(|i| Datum::text(*i)).collect()))
        };
        let holds = |item: &str| call_named(&env, "aclcontains", &[acl(&["=r*w/postgres"]), Datum::text(item)]);
        assert_eq!(holds("=r*/postgres")?, Datum::Bool(true));
        assert_eq!(holds("=w*/postgres")?, Datum::Bool(false));
        assert_eq!(holds(&format!("=r/{ACL_ROLE_OID}0"))?, Datum::Bool(false));
        let empty = call_named(&env, "aclcontains", &[acl(&[]), Datum::text("=r/postgres")]).unwrap_err();
        assert_eq!(empty.message, "ACL arrays must be one-dimensional");
        // PostgreSQL 18.6: hash_aclitem(makeaclitem(0, 10, 'SELECT,INSERT', true)) = 13
        assert_eq!(call_named(&env, "hash_aclitem", &[Datum::text("=a*r*/postgres")])?, Datum::Int4(13));
        // seed 0 keeps the 32-bit sum; other seeds hash it (hash_func: extended0 = standard).
        let item = Datum::text("=a*r*/postgres");
        assert_eq!(call_named(&env, "hash_aclitem_extended", &[item.clone(), Datum::Int8(0)])?, Datum::Int8(13));
        assert_ne!(call_named(&env, "hash_aclitem_extended", &[item, Datum::Int8(1)])?, Datum::Int8(13));
        Ok(())
    }

    #[test]
    fn filenodes_are_looked_up_in_their_tablespace() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let find = |ts: Oid, node: Oid| call_named(&env, "pg_filenode_relation", &[Datum::Oid(ts), Datum::Oid(node)]);
        assert_eq!(find(0, 2619)?, Datum::Oid(2619));
        assert_eq!(find(1664, 2619)?, Datum::Null);
        assert_eq!(find(1664, 1262)?, Datum::Oid(1262));
        assert_eq!(find(0, 1262)?, Datum::Null);
        assert_eq!(find(0, 0)?, Datum::Null);
        Ok(())
    }

    #[test]
    fn input_validity_and_error_info() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let valid = call_named(&env, "pg_input_is_valid", &[Datum::text("42"), Datum::text("int4")]);
        assert!(matches!(valid, Ok(Datum::Bool(true))));
        let invalid = call_named(&env, "pg_input_is_valid", &[Datum::text("abc"), Datum::text("int4")]);
        assert!(matches!(invalid, Ok(Datum::Bool(false))));
        match call_named(&env, "pg_input_error_info", &[Datum::text("abc"), Datum::text("int4")]) {
            Ok(Datum::Record(f)) => assert!(matches!(&f[3], Datum::Text(c) if c == "22P02")),
            _ => panic!("pg_input_error_info must return a record"),
        }
    }

    #[test]
    fn unknown_type_name_still_raises() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        match call_named(&env, "pg_input_is_valid", &[Datum::text("1"), Datum::text("nosuchtype")]) {
            Err(e) => assert_eq!(e.sqlstate.code(), "42704"),
            Ok(_) => panic!("unknown type must raise"),
        }
    }

    #[test]
    fn table_is_updatable_with_all_dml_bits() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let v = call_named(&env, "pg_relation_is_updatable", &[Datum::Oid(1259), Datum::Bool(true)]);
        assert!(matches!(v, Ok(Datum::Int4(28))));
    }

    #[test]
    fn tablespace_location_for_default_is_empty() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let v = call_named(&env, "pg_tablespace_location", &[Datum::Oid(0)]);
        assert!(matches!(v, Ok(Datum::Text(s)) if s.is_empty()));
    }
}

