//! Tuple routing and partition constraints (amendment pgarbor-exec-11). PG references:
//! `executor/execPartition.c` (`ExecFindPartition`, `get_partition_for_tuple`,
//! `ExecBuildSlotPartitionKeyDescription`), `partitioning/partbounds.c`
//! (`compute_partition_hash_value`), `executor/execMain.c` (`ExecPartitionCheck`,
//! `ExecPartitionCheckEmitError`).
//!
//! * [`route`]: a row of a partitioned table (in that table's column layout) descends through the
//!   partition tree to a leaf: at each level the key is computed, the partition whose bound accepts
//!   it is chosen (else the DEFAULT partition, else 23514 `no partition of relation "p" found for
//!   row` DETAIL `Partition key of the failing row contains (a) = (1).`), and the row is converted
//!   to the child's layout by column name.
//!   Each partition on the way is locked and used as it is defined once it is locked, by the list of
//!   partitions its parent had when the statement first routed a row through it. A row that the default
//!   partition no longer takes by then fails.
//! * [`check_partition_constraint`]: a row of a partition (in its own layout) satisfies its bound and
//!   every ancestor's bound (DEFAULT: no sibling accepts it). Direct INSERT/UPDATE/COPY into a
//!   partition and ATTACH/default-partition validation use it.
//! Partition descriptions are cached per statement in `StmtState::partitions`.
use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;

use pgarbor_catalog::model::{RelKind, Relation};
use pgarbor_catalog::partition::{self, PartitionBound, ResolvedBound};
use crate::plfunc::{FIRST_USER_OID, LANG_C, LANG_INTERNAL};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::cast::lookup::is_binary_coercible;
use pgarbor_types::{Datum, TypeId};

use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;

use crate::context::ExecContext;
use crate::error::{relation_lock_not_available, relation_vanished};
use crate::eval;
use crate::eval_call::call_support_proc;
use crate::runtime::Executor;
use crate::tabledesc::{bind_stored_text, columns_to_input_refs, table_desc, TableDesc};

/// One partitioned table's routing description.
#[derive(Debug)]
pub struct PartInfo {
    pub oid: Oid,
    pub name: String,
    pub strategy: u8,
    pub key_types: Vec<TypeId>,
    /// `key_types` with the collation of each item.
    pub key_orders: Vec<partition::KeyOrder>,
    pub key_names: Vec<String>,
    /// Non-default partitions with their bounds, in descriptor order.
    pub children: Vec<(Oid, ResolvedBound)>,
    /// The one of `children` that is being detached.
    pub leaving: Option<Oid>,
    pub default: Option<Oid>,
    /// Extended hash support procs per key item (hash strategy).
    pub hash_procs: Vec<Oid>,
}

/// Per-statement caches (`StmtState::partitions`).
#[derive(Debug, Default)]
pub struct PartCache {
    infos: HashMap<Oid, Rc<PartInfo>>,
    /// What rows are still routed by after the statement began to read a newer catalog (PG
    /// `es_partition_directory`): partitions attached since are for the next statement.
    choices: HashMap<Oid, Rc<PartInfo>>,
    /// (partitioned table, row relation) -> key item expressions over the row relation's full row
    /// (`None` for plain column keys, which are mapped by slot).
    keys: HashMap<(Oid, Oid), Rc<Vec<KeyItem>>>,
}

impl PartCache {
    /// Go on routing by the descriptions so far; [`part_info`] reads new ones.
    pub(crate) fn keep_choices(&mut self) {
        for (oid, info) in self.infos.drain() {
            self.choices.entry(oid).or_insert(info);
        }
    }
}

/// How to compute one key item from a row of some relation.
#[derive(Debug, Clone)]
pub enum KeyItem {
    Slot(usize),
    Missing,
    Expr(BoundExpr),
}

fn relation<'s>(cx: &'s ExecContext, oid: Oid) -> Result<&'s Relation> {
    cx.se.env.snapshot().relation(oid).ok_or_else(|| relation_vanished(oid))
}

/// PG `MaxAllocSize` (`memutils.h`): largest single `palloc` request (1 GiB - 1).
const MAX_ALLOC_SIZE: u64 = 0x3fff_ffff;

/// Match PG `create_hash_bounds` (`partbounds.c`): `palloc(greatest_modulus * sizeof(int))`.
/// Because every hash partition modulus must divide the next larger one, `greatest_modulus`
/// equals the maximum modulus across the hash partitions.
fn check_hash_bounds_alloc(children: &[(Oid, ResolvedBound)]) -> Result<()> {
    let greatest = children
        .iter()
        .filter_map(|(_, b)| match b {
            ResolvedBound::Hash { modulus, .. } => Some(u64::from(*modulus)),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let size = greatest.saturating_mul(4);
    if size > MAX_ALLOC_SIZE {
        return Err(PgError::internal(format!("invalid memory alloc request size {size}")));
    }
    Ok(())
}

/// Routing description of partitioned table `oid` (cached), checking hash bound allocation limits
/// as PG `RelationBuildPartitionDesc` (`create_hash_bounds`) does.
pub fn part_info(cx: &ExecContext, oid: Oid) -> Result<Rc<PartInfo>> {
    let info = part_info_unchecked(cx, oid)?;
    if info.strategy == b'h' {
        check_hash_bounds_alloc(&info.children)?;
    }
    Ok(info)
}

/// Cached routing description without the `create_hash_bounds` allocation limit check (for callers
/// like `satisfies_hash_partition` and direct partition checks that do not build `PartitionDesc`).
fn part_info_unchecked(cx: &ExecContext, oid: Oid) -> Result<Rc<PartInfo>> {
    if let Some(hit) = cx.stmt.partitions.borrow().infos.get(&oid) {
        return Ok(Rc::clone(hit));
    }
    let snap = cx.se.env.snapshot().clone();
    let rel = snap.relation(oid).ok_or_else(|| relation_vanished(oid))?;
    let key = rel
        .partition_key
        .as_ref()
        .ok_or_else(|| PgError::internal(format!("relation \"{}\" has no partition key", rel.name)))?;
    let key_types = partition::key_types(rel);
    let env = &cx.se.env;
    let key_names = partition::key_names(env, rel);
    let key_orders = partition::key_orders(env, rel);
    let mut children = Vec::new();
    let mut default = None;
    let mut leaving = None;
    for c in snap.ordered_partitions(rel) {
        let Some(crel) = snap.relation(c) else { continue };
        let Some((_, text)) = &crel.partition_of else { continue };
        if crel.detach_pending {
            leaving = Some(c);
        }
        let bound = PartitionBound::parse(text)?;
        if bound.is_default() {
            default = Some(c);
            continue;
        }
        children.push((c, bound.resolve(env, &key_types)?));
    }
    let hash_procs = if key.strategy == b'h' {
        partition::hash_procs(env, rel)?
    } else {
        Vec::new()
    };
    let info = Rc::new(PartInfo {
        oid,
        name: rel.name.clone(),
        strategy: key.strategy,
        key_types,
        key_orders,
        key_names,
        children,
        leaving,
        default,
        hash_procs,
    });
    cx.stmt.partitions.borrow_mut().infos.insert(oid, Rc::clone(&info));
    Ok(info)
}

/// Key items of partitioned table `keyrel` computed over rows of `row_rel` (cached). A `Slot` is a
/// position in `row_rel`'s layout. An `Expr` reads a row of `keyrel` itself: it is bound to that table,
/// whose name and row type a whole-row reference takes (PG `FormPartitionKeyDatum`).
fn key_items(cx: &ExecContext, keyrel: Oid, row_rel: Oid) -> Result<Rc<Vec<KeyItem>>> {
    if let Some(hit) = cx.stmt.partitions.borrow().keys.get(&(keyrel, row_rel)) {
        return Ok(Rc::clone(hit));
    }
    let krel = relation(cx, keyrel)?.clone();
    let rrel = relation(cx, row_rel)?.clone();
    let key = krel
        .partition_key
        .as_ref()
        .ok_or_else(|| PgError::internal(format!("relation \"{}\" has no partition key", krel.name)))?;
    let mut exprs = key.exprs.iter();
    let mut items = Vec::with_capacity(key.columns.len());
    for a in &key.columns {
        if *a > 0 {
            let name = krel.column(*a).map(|c| c.name.clone()).unwrap_or_default();
            items.push(match rrel.column_by_name(&name) {
                Some(c) => KeyItem::Slot((c.attnum - 1) as usize),
                None => KeyItem::Missing,
            });
        } else {
            let e = exprs.next().ok_or_else(|| PgError::internal("partition key expression missing"))?;
            let bound = columns_to_input_refs(bind_stored_text(&cx.se, e, keyrel)?)?;
            items.push(KeyItem::Expr(bound));
        }
    }
    let items = Rc::new(items);
    cx.stmt.partitions.borrow_mut().keys.insert((keyrel, row_rel), Rc::clone(&items));
    Ok(items)
}

/// Key values of partitioned table `keyrel` for `row` (a full row of relation `row_rel`).
pub fn key_values(ex: &mut Executor, keyrel: Oid, row_rel: Oid, row: &[Datum]) -> Result<Vec<Datum>> {
    let items = key_items(&*ex.cx, keyrel, row_rel)?;
    let mut out = Vec::with_capacity(items.len());
    // The row in `keyrel`'s layout, for the expressions, when it is a row of one of its partitions.
    let mut key_row: Option<Vec<Datum>> = None;
    for it in items.iter() {
        out.push(match it {
            KeyItem::Slot(s) => row.get(*s).cloned().unwrap_or(Datum::Null),
            KeyItem::Missing => Datum::Null,
            KeyItem::Expr(e) if row_rel == keyrel => eval::eval(ex, e, row)?,
            KeyItem::Expr(e) => {
                if key_row.is_none() {
                    let from = table_desc(&*ex.cx, row_rel)?;
                    let to = table_desc(&*ex.cx, keyrel)?;
                    key_row = Some(convert_row(&from, &to, row));
                }
                eval::eval(ex, e, key_row.as_deref().unwrap_or(row))?
            }
        });
    }
    Ok(out)
}

/// Lock the partitions of `table`, which is locked, that can hold a row with `values` in the columns
/// `attnums`, and return the leaves among them: what PG's pruning leaves of the query of a foreign key. Each
/// table is locked before it is described. A level whose partition key takes more than those columns keeps
/// all its partitions. A partition whose detach is pending is neither locked nor returned: these queries use
/// a new snapshot (PG `find_inheritance_children_extended` omits it), whatever the transaction reads.
pub(crate) fn lock_for_key(ex: &mut Executor, table: Oid, attnums: &[i16], values: &[Datum], mode: LockMode) -> Result<Vec<Oid>> {
    if relation(&*ex.cx, table)?.kind != RelKind::PartitionedTable {
        return Ok(vec![table]);
    }
    let td = table_desc(&*ex.cx, table)?;
    let info = part_info(&*ex.cx, table)?;
    let items = key_items(&*ex.cx, table, table)?;
    let given = |item: &KeyItem| matches!(item, KeyItem::Slot(s) if attnums.iter().any(|a| *a as usize == s + 1));
    let children = if items.iter().all(given) {
        let mut row = vec![Datum::Null; td.cols.len()];
        for (attnum, value) in attnums.iter().zip(values) {
            set_column(&mut row, *attnum, value.clone())?;
        }
        let key = key_values(ex, table, table, &row)?;
        find_partition(ex, &info, &key, false)?.into_iter().collect()
    } else {
        let snap = ex.cx.se.env.snapshot();
        let mut all = snap.inheritance_children(table);
        all.retain(|c| snap.relation(*c).is_some_and(|r| !r.detach_pending));
        all
    };
    let mut leaves = Vec::new();
    for child in children {
        crate::fk::lock_checked_table(ex, child, mode)?;
        // The partition can lay out its columns differently.
        let child_td = table_desc(&*ex.cx, child)?;
        let own: Option<Vec<i16>> = attnums
            .iter()
            .map(|a| td.cols.iter().find(|c| c.attnum == *a).and_then(|c| child_td.col_by_name(&c.name)).map(|c| c.attnum))
            .collect();
        let own = own.ok_or_else(|| PgError::internal("partition column is missing"))?;
        leaves.extend(lock_for_key(ex, child, &own, values, mode)?);
    }
    Ok(leaves)
}

fn set_column(row: &mut [Datum], attnum: i16, value: Datum) -> Result<()> {
    let slot = usize::try_from(attnum - 1).ok().and_then(|i| row.get_mut(i));
    *slot.ok_or_else(|| PgError::internal("partition key column is missing"))? = value;
    Ok(())
}

/// PG `compute_partition_hash_value`.
fn row_hash(ex: &mut Executor, info: &PartInfo, key: &[Datum]) -> Result<u64> {
    let mut h: u64 = 0;
    for (i, v) in key.iter().enumerate() {
        if v.is_null() {
            continue;
        }
        let proc = info
            .hash_procs
            .get(i)
            .copied()
            .ok_or_else(|| PgError::internal("no extended hash function for partition key"))?;
        let (ty, collation) = info.key_orders.get(i).map_or((TypeId::TEXT, 0), |k| (k.ty, k.collation));
        let args = [v.clone(), Datum::Int8(partition::HASH_PARTITION_SEED as i64)];
        let r = call_support_proc(ex, proc, &args, &[ty, TypeId::INT8], TypeId::INT8, collation)?;
        let hv = match r {
            Datum::Int8(x) => x as u64,
            _ => return Err(PgError::internal("extended hash function did not return bigint")),
        };
        h = partition::hash_combine64(h, hv);
    }
    Ok(h)
}

/// `pg_proc` row of `satisfies_hash_partition(oid, integer, integer, VARIADIC "any")`.
pub(crate) const SATISFIES_HASH_PARTITION: Oid = 5028;

/// Whether a row with the key values after the first three arguments belongs to the partition of the hash partitioned table
/// `args[0]` with modulus `args[1]` and remainder `args[2]`. `variadic`: one array has all the key values.
pub(crate) fn satisfies_hash_partition(ex: &mut Executor, args: &[Datum], arg_types: &[TypeId], variadic: bool) -> Result<Datum> {
    let invalid = |message: String| PgError::new(SqlState::INVALID_PARAMETER_VALUE, message);
    let [parent, modulus, remainder, values @ ..] = args else {
        return Err(PgError::internal("satisfies_hash_partition without a partition"));
    };
    let (Datum::Oid(parent), Datum::Int4(modulus), Datum::Int4(remainder)) = (parent, modulus, remainder) else {
        return Ok(Datum::Bool(false));
    };
    if *modulus <= 0 {
        return Err(invalid("modulus for hash partition must be an integer value greater than zero".into()));
    }
    if *remainder < 0 {
        return Err(invalid("remainder for hash partition must be an integer value greater than or equal to zero".into()));
    }
    if remainder >= modulus {
        return Err(invalid("remainder for hash partition must be less than modulus".into()));
    }
    let info = match ex.cx.se.env.snapshot().relation(*parent) {
        None => return Err(PgError::internal(format!("could not open relation with OID {parent}"))),
        Some(rel) if rel.partition_key.as_ref().is_none_or(|key| key.strategy != b'h') => {
            return Err(invalid(format!("\"{}\" is not a hash partitioned table", rel.name)));
        }
        Some(_) => part_info_unchecked(&*ex.cx, *parent)?,
    };
    let wrong_count = |given: usize| {
        let wanted = info.key_types.len();
        invalid(format!("number of partitioning columns ({wanted}) does not match number of partition keys provided ({given})"))
    };
    let shown = |ex: &Executor, ty: Oid| pgarbor_types::names::format_type(&ex.cx.se.env, ty, -1);
    let key: Vec<Datum> = if variadic {
        let [Datum::Array(array)] = values else { return Ok(Datum::Bool(false)) };
        if let Some((i, ty)) = info.key_types.iter().enumerate().find(|(_, ty)| ty.oid != array.elem) {
            let (wanted, given) = (shown(ex, ty.oid)?, shown(ex, array.elem)?);
            let column = i + 1;
            return Err(invalid(format!(
                "column {column} of the partition key has type \"{wanted}\", but supplied value is of type \"{given}\""
            )));
        }
        array.items.to_vec()
    } else {
        if values.len() != info.key_types.len() {
            return Err(wrong_count(values.len()));
        }
        for (i, (ty, given)) in info.key_types.iter().zip(arg_types.iter().skip(3)).enumerate() {
            if ty.oid != given.oid && !is_binary_coercible(&ex.cx.se.env, given.oid, ty.oid)? {
                let (wanted, given) = (shown(ex, ty.oid)?, shown(ex, given.oid)?);
                let column = i + 1;
                return Err(invalid(format!(
                    "column {column} of the partition key has type {wanted}, but supplied value is of type {given}"
                )));
            }
        }
        values.to_vec()
    };
    if key.len() != info.key_types.len() {
        return Err(wrong_count(key.len()));
    }
    let hash = row_hash(ex, &info, &key)?;
    Ok(Datum::Bool(hash % u64::from(modulus.unsigned_abs()) == u64::from(remainder.unsigned_abs())))
}

/// Call a btree operator class comparison function (PG `FunctionCall2Coll(&partsupfunc[i], ...)`).
pub(crate) fn call_cmp_proc(ex: &mut Executor, proc: Oid, collation: Oid, ty: TypeId, a: &Datum, b: &Datum) -> Result<Ordering> {
    if proc >= FIRST_USER_OID && ex.cx.se.env.is_icu_collation(collation) {
        let has_body = ex
            .cx
            .se
            .env
            .snapshot()
            .function(proc)
            .is_none_or(|f| ![LANG_INTERNAL, LANG_C].contains(&f.language));
        if has_body {
            return Err(PgError::unimplemented("SQL-14", "user-defined functions and operators with ICU collations"));
        }
    }
    let r = call_support_proc(ex, proc, &[a.clone(), b.clone()], &[ty, ty], TypeId::INT4, collation)?;
    match r {
        Datum::Int4(n) => Ok(n.cmp(&0)),
        _ => Err(PgError::internal("comparison function did not return integer")),
    }
}

/// The partition of `info` accepting `key`, else the default partition. With `leaving`, one that is being
/// detached still accepts what its bound says.
fn find_partition(ex: &mut Executor, info: &PartInfo, key: &[Datum], leaving: bool) -> Result<Option<Oid>> {
    let mut hash: Option<u64> = None;
    for (oid, bound) in info.children.iter().filter(|(oid, _)| leaving || info.leaving != Some(*oid)) {
        if let ResolvedBound::Hash { .. } = bound {
            if hash.is_none() {
                hash = Some(row_hash(ex, info, key)?);
            }
        }
        let h = hash.unwrap_or(0);
        let env = ex.cx.se.env.clone();
        let accepted = partition::bound_accepts_with(
            &env,
            &info.key_orders,
            bound,
            key,
            &mut || Ok(h),
            &mut |proc, collation, ty, a, b| call_cmp_proc(ex, proc, collation, ty, a, b),
        )?;
        if accepted {
            return Ok(Some(*oid));
        }
    }
    Ok(info.default)
}

/// `(a, b) = (1, null)` description of a key.
fn key_description(ex: &Executor, info: &PartInfo, key: &[Datum]) -> Result<String> {
    let io = ex.cx.se.io_ctx();
    let mut vals = Vec::with_capacity(key.len());
    for (i, v) in key.iter().enumerate() {
        vals.push(if v.is_null() {
            "null".to_string()
        } else {
            pgarbor_types::io::output(&io, info.key_types.get(i).copied().unwrap_or(TypeId::TEXT), v)?
        });
    }
    Ok(format!("({}) = ({})", info.key_names.join(", "), vals.join(", ")))
}

/// Convert a row of `from` to the layout of `to` (columns matched by name; others NULL).
pub fn convert_row(from: &TableDesc, to: &TableDesc, row: &[Datum]) -> Vec<Datum> {
    if from.oid == to.oid {
        return row.to_vec();
    }
    to.cols
        .iter()
        .map(|c| {
            if c.dropped {
                return Datum::Null;
            }
            match from.col_by_name(&c.name) {
                Some(fc) => row.get((fc.attnum - 1) as usize).cloned().unwrap_or(Datum::Null),
                None => Datum::Null,
            }
        })
        .collect()
}

/// Lock a partition the first time the statement routes a row to it, in the mode of its target. The
/// partition is then used as it is defined now (PG `ExecInitPartitionInfo` opens it): while this
/// statement waited, or since it started, it can have got an index or a constraint.
fn lock_routed(ex: &mut Executor, partition: Oid) -> Result<()> {
    if ex.rt.routed.contains(&partition) {
        return Ok(());
    }
    if !ex.txn().lock_named_relation(partition, LockMode::RowExclusive, WaitPolicy::Block)? {
        let name = relation(&*ex.cx, partition)?.name.clone();
        return Err(relation_lock_not_available(&name));
    }
    if ex.cx.txn.catalog_moved_on()? {
        let latest = crate::utility::latest_catalog(ex.cx)?;
        ex.cx.read_newer_catalog(latest);
    }
    ex.rt.routed.insert(partition);
    Ok(())
}

/// Route a row of partitioned table `td` (in `td`'s layout) to its leaf partition (module docs).
pub fn route(ex: &mut Executor, td: Rc<TableDesc>, row: Vec<Datum>) -> Result<(Rc<TableDesc>, Vec<Datum>)> {
    let mut td = td;
    let mut row = row;
    let mut depth = 0;
    // PG `ExecFindPartition`: no point in routing a row that does not belong in the target itself.
    if !check_partition_constraint(ex, &td, &row)? {
        return Err(partition_constraint_error(ex, &td, &row));
    }
    while td.kind == RelKind::PartitionedTable {
        depth += 1;
        if depth > 64 {
            return Err(PgError::internal("partition tree too deep"));
        }
        let choice = ex.cx.stmt.partitions.borrow().choices.get(&td.oid).cloned();
        let info = match choice {
            Some(info) => info,
            None => part_info(&*ex.cx, td.oid)?,
        };
        let key = key_values(ex, td.oid, td.oid, &row)?;
        // PG `ExecInitPartitionDispatchInfo`: a transaction that keeps its snapshot can still store into
        // a partition that is being detached.
        let keeps_snapshot = !ex.txn().isolation().uses_statement_snapshot();
        let child = match find_partition(ex, &info, &key, keeps_snapshot)? {
            Some(c) => c,
            None => {
                let e = PgError::new(
                    SqlState::CHECK_VIOLATION,
                    format!("no partition of relation \"{}\" found for row", info.name),
                );
                let columns = info.key_names.iter().map(|name| td.col_by_name(name).map(|c| c.attnum));
                let detail = match crate::visible::key(ex, td.oid, columns)? {
                    true => Some(format!("Partition key of the failing row contains {}.", key_description(ex, &info, &key)?)),
                    false => None,
                };
                return Err(crate::visible::with_detail(e, detail).with_table(&td.schema, &td.name));
            }
        };
        lock_routed(ex, child)?;
        let ctd = table_desc(&*ex.cx, child)?;
        row = convert_row(&td, &ctd, &row);
        // The default partition does not take the rows of a partition attached since the statement chose
        // from the list, or of one that is still being detached.
        if info.default == Some(child) {
            let now = part_info(&*ex.cx, td.oid)?;
            let same = Rc::ptr_eq(&info, &now) && now.leaving.is_none();
            if !same && find_partition(ex, &now, &key, true)? != Some(child) {
                return Err(partition_constraint_error(ex, &ctd, &row));
            }
        }
        td = ctd;
    }
    if let Some(stats) = &mut ex.cx.stmt.trigger_stats {
        stats.routed_to(td.oid);
    }
    Ok((td, row))
}

/// Does `row` (layout of partition `td`) satisfy `td`'s partition constraint, including every
/// ancestor's? Non-partitions always pass.
pub fn check_partition_constraint(ex: &mut Executor, td: &TableDesc, row: &[Datum]) -> Result<bool> {
    let mut cur = td.oid;
    let mut depth = 0;
    loop {
        depth += 1;
        if depth > 64 {
            return Err(PgError::internal("partition tree too deep"));
        }
        let parent = match relation(&*ex.cx, cur)?.partition_of.as_ref() {
            Some((p, _)) => *p,
            None => return Ok(true),
        };
        // PG `ExecPartitionCheck` evaluates the partition's own bound (e.g. `satisfies_hash_partition`)
        // without calling `RelationBuildPartitionDesc` on the parent.
        let info = part_info_unchecked(&*ex.cx, parent)?;
        let key = key_values(ex, parent, td.oid, row)?;
        let accepted = find_partition(ex, &info, &key, true)?;
        if accepted != Some(cur) {
            return Ok(false);
        }
        cur = parent;
    }
}

/// 23514 `new row for relation "p1" violates partition constraint` + failing row.
pub fn partition_constraint_error(ex: &Executor, td: &TableDesc, row: &[Datum]) -> PgError {
    let e = PgError::new(
        SqlState::CHECK_VIOLATION,
        format!("new row for relation \"{}\" violates partition constraint", td.name),
    );
    crate::visible::with_detail(e, crate::visible::failing_row(ex, td, row).unwrap_or_default())
    .with_table(&td.schema, &td.name)
}

/// Insert-side handling of a row for table `td` (already assembled in `td`'s layout): route a
/// partitioned table's row to its leaf, or check a directly targeted partition's constraint.
/// Returns the table and row to store.
pub fn prepare_insert(ex: &mut Executor, td: Rc<TableDesc>, row: Vec<Datum>) -> Result<(Rc<TableDesc>, Vec<Datum>)> {
    if td.kind == RelKind::PartitionedTable {
        return route(ex, td, row);
    }
    Ok((td, row))
}

/// After NOT NULL / CHECK passed for a row inserted directly into partition `td`.
pub fn check_direct_insert(ex: &mut Executor, td: &TableDesc, row: &[Datum]) -> Result<()> {
    if is_partition(&*ex.cx, td.oid)? && !check_partition_constraint(ex, td, row)? {
        return Err(partition_constraint_error(ex, td, row));
    }
    Ok(())
}

/// Is `oid` a partition (`relispartition`)?
pub fn is_partition(cx: &ExecContext, oid: Oid) -> Result<bool> {
    Ok(relation(cx, oid)?.partition_of.is_some())
}
