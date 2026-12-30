//! Per-object dependency derivation helpers for [`super::DepGraph`].
use super::DepEntry;
use crate::data::CatalogData;
use crate::model::*;
use crate::snapshot::CatalogSnapshot;
use pgarbor_common::Oid;
use std::collections::{HashMap, HashSet};

// ------------------------------------------------------------------------------------------------
// Derivation helpers
// ------------------------------------------------------------------------------------------------

/// Record `dependent -> referenced (deptype)` unless the referenced object is pinned or the edge is
/// a self-reference.
fn push(out: &mut Vec<DepEntry>, dependent: ObjectAddress, referenced: ObjectAddress, deptype: DepType) {
    let text_only = referenced == ObjectAddress::type_in_text(referenced.oid);
    if referenced.is_pinned() || dependent == referenced || text_only {
        return;
    }
    out.push(DepEntry { dependent, referenced, deptype });
}


/// Every `depends_on` entry of `expr` as a Normal edge from `dependent`.
fn push_expr_normal(out: &mut Vec<DepEntry>, dependent: ObjectAddress, expr: &StoredExpr) {
    for d in &expr.depends_on {
        push(out, dependent, *d, DepType::Normal);
    }
}

pub(super) fn derive_relation(snapshot: &CatalogSnapshot, r: &Relation, out: &mut Vec<DepEntry>) {
    let me = ObjectAddress::relation(r.oid);
    push(out, me, ObjectAddress::namespace(r.namespace), DepType::Normal);
    if let Some(f) = &r.foreign {
        push(out, me, ObjectAddress::new(ObjClass::ForeignServer, f.server), DepType::Normal);
    }

    if r.rowtype != 0 && r.kind.has_rowtype() {
        let rt = ObjectAddress::type_(r.rowtype);
        push(out, rt, me, DepType::Internal);
        if r.array_type != 0 {
            push(out, ObjectAddress::type_(r.array_type), rt, DepType::Internal);
        }
    }

    for c in &r.columns {
        if c.dropped {
            continue;
        }
        let col = ObjectAddress::column(r.oid, c.attnum);
        if c.type_id.oid != 0 {
            push(out, col, ObjectAddress::type_(c.type_id.oid), DepType::Normal);
        }
        if c.collation != 0 && snapshot.user_collation(c.collation).is_some() {
            push(out, col, ObjectAddress::new(ObjClass::Collation, c.collation), DepType::Normal);
        }
        if let Some(def) = &c.default {
            let ad = ObjectAddress::new(ObjClass::AttrDefault, def.oid);
            let t = if c.generated.is_some() { DepType::Internal } else { DepType::Auto };
            push(out, ad, col, t);
            push_expr_normal(out, ad, &def.expr);
        }
        // A partition shares the identity sequence of its partitioned table, which alone owns it.
        if let Some(id) = c.identity.as_ref().filter(|_| r.partition_of.is_none()) {
            push(out, ObjectAddress::relation(id.sequence), col, DepType::Internal);
        }
    }

    if let Some(v) = &r.view {
        // PG records no dependency for the type of a column reference: a view selecting a column of
        // type `t` reaches `t` through that column, which is what DROP TYPE CASCADE reports.
        let through_column = |ty: Oid| {
            v.query.depends_on.iter().filter(|d| d.class == ObjClass::Relation && d.sub_id != 0).any(|d| {
                let column = snapshot.relation(d.oid).and_then(|t| t.columns.iter().find(|c| i32::from(c.attnum) == d.sub_id));
                column.is_some_and(|c| c.type_id.oid == ty)
            })
        };
        // PG `eliminate_duplicate_dependencies`: a whole-table reference gives way to the column references of
        // the same table (a view over `select *` depends on each column, not on the table).
        let whole_covered = |d: &crate::model::ObjectAddress| {
            d.class == ObjClass::Relation
                && d.sub_id == 0
                && v.query.depends_on.iter().any(|x| x.class == ObjClass::Relation && x.oid == d.oid && x.sub_id != 0)
        };
        for d in v.query.depends_on.iter().filter(|d| !(d.class == ObjClass::Type && through_column(d.oid)) && !whole_covered(d)) {
            push(out, me, *d, DepType::Normal);
        }
    }

    // A user rule goes with its relation; everything else its condition and actions name blocks DROP.
    for rule in &r.rules {
        let addr = ObjectAddress::new(ObjClass::Rewrite, rule.oid);
        push(out, addr, me, DepType::Auto);
        for d in rule.depends_on.iter().filter(|d| !(d.class == ObjClass::Relation && d.oid == r.oid && d.sub_id == 0)) {
            push(out, addr, *d, DepType::Normal);
        }
    }

    // PG `CreatePolicy`: a policy goes with its table; what its expressions name (the table's own
    // columns included) blocks DROP, or takes the policy along under CASCADE.
    for policy in &r.policies {
        let addr = ObjectAddress::new(ObjClass::Policy, policy.oid);
        push(out, addr, me, DepType::Auto);
        for e in [&policy.using, &policy.with_check].into_iter().flatten() {
            for d in e.depends_on.iter().filter(|d| !(d.class == ObjClass::Relation && d.oid == r.oid && d.sub_id == 0)) {
                // PG `eliminate_duplicate_dependencies`: a column of an object stands for the whole of it.
                let covered = d.class == ObjClass::Relation
                    && d.sub_id == 0
                    && e.depends_on.iter().any(|c| c.class == d.class && c.oid == d.oid && c.sub_id != 0);
                if !covered {
                    push(out, addr, *d, DepType::Normal);
                }
            }
        }
    }

    // Inheritance (amendment pgarbor-catalog-09): a child depends on each parent, AUTO for a
    // partition (dropped silently with its parent), NORMAL for regular inheritance.
    let partition_parent = r.partition_of.as_ref().map(|(p, _)| *p);
    for p in &r.inherits {
        let t = if Some(*p) == partition_parent { DepType::Auto } else { DepType::Normal };
        push(out, me, ObjectAddress::relation(*p), t);
    }
    if let Some(p) = partition_parent
        && !r.inherits.contains(&p) {
            push(out, me, ObjectAddress::relation(p), DepType::Auto);
        }
    if r.access_method != 0 {
        let am = ObjectAddress::new(ObjClass::AccessMethod, r.access_method);
        push(out, ObjectAddress::relation(r.oid), am, DepType::Normal);
    }
    if let Some(t) = r.of_type {
        push(out, me, ObjectAddress::new(ObjClass::Type, t), DepType::Normal);
    }
    if let Some(k) = &r.partition_key {
        // PG `StorePartitionKey`: the key's collations and operator classes; builtin ones are pinned.
        for c in k.collations.iter().chain(&k.expr_collations).filter(|c| **c != 0) {
            push(out, me, ObjectAddress::new(ObjClass::Collation, *c), DepType::Normal);
        }
        for c in k.opclasses.iter().filter(|c| **c != 0) {
            push(out, me, ObjectAddress::new(ObjClass::OpClass, *c), DepType::Normal);
        }
        for e in &k.exprs {
            for d in e.depends_on.iter().filter(|d| !(d.class == ObjClass::Relation && d.oid == r.oid)) {
                push(out, me, *d, DepType::Normal);
            }
        }
        // The key's columns are internal parts of the table: whatever would drop one (a cascaded
        // type, say) drops the whole table.
        let in_exprs = k.exprs.iter().flat_map(|e| &e.depends_on);
        let in_exprs = in_exprs.filter(|d| d.class == ObjClass::Relation && d.oid == r.oid).map(|d| d.sub_id);
        for sub_id in k.columns.iter().map(|c| i32::from(*c)).chain(in_exprs).filter(|c| *c > 0) {
            let column = ObjectAddress { class: ObjClass::Relation, oid: r.oid, sub_id };
            push(out, column, ObjectAddress::relation(r.oid), DepType::Internal);
        }
    }
}

pub(super) fn derive_sequence(s: &Sequence, out: &mut Vec<DepEntry>) {
    let me = ObjectAddress::relation(s.oid);
    push(out, me, ObjectAddress::namespace(s.namespace), DepType::Normal);
    if let Some((rel, attnum)) = s.owned_by {
        let t = if s.identity { DepType::Internal } else { DepType::Auto };
        push(out, me, ObjectAddress::column(rel, attnum), t);
    }
}

pub(super) fn derive_index(i: &Index, out: &mut Vec<DepEntry>) {
    let me = ObjectAddress::relation(i.oid);
    // A partition of a partitioned index goes and stays with its parent index and its table.
    if i.parent != 0 {
        push(out, me, ObjectAddress::relation(i.parent), DepType::PartitionPri);
        push(out, me, ObjectAddress::relation(i.table), DepType::PartitionSec);
    }
    if let Some(c) = i.constraint {
        push(out, me, ObjectAddress::constraint(c), DepType::Internal);
    }
    // The constraint holds the columns of its index (PG `index_create`). `has_simple_col`: a plain key
    // column, not a column that only an expression mentions (PG `have_simple_col`).
    let mut has_simple_col = i.constraint.is_some();
    // Expression dependency: anything on the index's own table is Auto, the rest Normal.
    let expr_dep = |out: &mut Vec<DepEntry>, d: &ObjectAddress| {
        if d.class == ObjClass::Relation && d.oid == i.table {
            push(out, me, *d, DepType::Auto);
        } else {
            push(out, me, *d, DepType::Normal);
        }
    };
    for k in &i.keys {
        // User collations / operator classes of the key (amendment pgarbor-catalog-09); builtin
        // ones are pinned and skipped by `push`.
        if k.collation != 0 {
            push(out, me, ObjectAddress::new(ObjClass::Collation, k.collation), DepType::Normal);
        }
        if k.opclass != 0 {
            push(out, me, ObjectAddress::new(ObjClass::OpClass, k.opclass), DepType::Normal);
        }
        if let Some(att) = k.column.filter(|_| i.constraint.is_none()) {
            has_simple_col = true;
            push(out, me, ObjectAddress::column(i.table, att), DepType::Auto);
        }
        if let Some(e) = &k.expr {
            for d in &e.depends_on {
                expr_dep(out, d);
            }
        }
    }
    if let Some(p) = &i.predicate {
        for d in &p.depends_on {
            expr_dep(out, d);
        }
    }
    // A constraint's `conkey` lists only key columns, but its INCLUDE columns take it along too
    // (PG `CreateConstraintEntry` records every index attribute).
    if let Some(c) = i.constraint {
        for att in i.include_columns().iter().filter_map(|k| k.column) {
            push(out, ObjectAddress::constraint(c), ObjectAddress::column(i.table, att), DepType::Auto);
        }
    }
    // An index with no plain key column depends on its whole table too, even when its expressions
    // name columns of it (PG `index_create`: `if (!have_simple_col)`).
    if !has_simple_col {
        push(out, me, ObjectAddress::relation(i.table), DepType::Auto);
    }
}

/// PG `CreateTriggerFiringOn`: function (normal), table and FROM table (auto), the constraint row of a
/// constraint trigger (internal, constraint on trigger), partition links, UPDATE OF and WHEN columns.
pub(super) fn derive_trigger(t: &Trigger, me: ObjectAddress, out: &mut Vec<DepEntry>) {
    let table = ObjectAddress::relation(t.relation);
    push(out, me, ObjectAddress::proc(t.function), DepType::Normal);
    push(out, me, table, DepType::Auto);
    if t.constraint_relation != 0 {
        push(out, me, ObjectAddress::relation(t.constraint_relation), DepType::Auto);
    }
    if t.constraint != 0 {
        push(out, ObjectAddress::constraint(t.constraint), me, DepType::Internal);
    }
    if t.parent != 0 {
        push(out, me, ObjectAddress::new(ObjClass::Trigger, t.parent), DepType::PartitionPri);
        push(out, me, table, DepType::PartitionSec);
    }
    for c in &t.columns {
        push(out, me, ObjectAddress::column(t.relation, *c), DepType::Normal);
    }
    if let Some(w) = &t.when {
        push_expr_normal(out, me, w);
    }
}

pub(super) fn derive_constraint(c: &Constraint, out: &mut Vec<DepEntry>) {
    let me = ObjectAddress::constraint(c.oid);
    if c.parent != 0 && !c.is_domain_constraint() && c.index != 0 && c.fk.is_none() {
        push(out, me, ObjectAddress::constraint(c.parent), DepType::PartitionPri);
        push(out, me, ObjectAddress::relation(c.table), DepType::PartitionSec);
    }
    // A row for a partition of the referenced table is part of the row above it (PG `addFkConstraint`).
    if c.referenced_side {
        push(out, me, ObjectAddress::constraint(c.parent), DepType::Internal);
        if let Some(fk) = c.fk.as_ref() {
            for k in &fk.ref_columns {
                push(out, me, ObjectAddress::column(fk.ref_table, *k), DepType::Normal);
            }
            push(out, me, ObjectAddress::relation(fk.ref_index), DepType::Normal);
        }
        return;
    }
    // A derived foreign key lives and dies with the one it comes from.
    let derived_fk = c.parent != 0 && c.fk.is_some();
    if derived_fk {
        push(out, me, ObjectAddress::constraint(c.parent), DepType::PartitionPri);
        push(out, me, ObjectAddress::relation(c.table), DepType::PartitionSec);
    }
    if c.is_domain_constraint() {
        push(out, me, ObjectAddress::type_(c.domain), DepType::Auto);
        if let Some(e) = &c.check {
            push_expr_normal(out, me, e);
        }
        return;
    }
    if c.table == 0 {
        return;
    }
    if c.columns.is_empty() {
        // CreateConstraintEntry: no conkey -> the constraint hangs off the whole table.
        push(out, me, ObjectAddress::relation(c.table), DepType::Auto);
    }
    for k in &c.columns {
        push(out, me, ObjectAddress::column(c.table, *k), DepType::Auto);
    }
    match c.kind {
        ConstraintKind::Check => {
            if let Some(e) = &c.check {
                push_expr_normal(out, me, e);
            }
        }
        ConstraintKind::ForeignKey => {
            if let Some(fk) = c.fk.as_ref().filter(|_| !derived_fk) {
                for k in &fk.ref_columns {
                    push(out, me, ObjectAddress::column(fk.ref_table, *k), DepType::Normal);
                }
                if fk.ref_columns.is_empty() {
                    push(out, me, ObjectAddress::relation(fk.ref_table), DepType::Normal);
                }
                if fk.ref_index != 0 {
                    push(out, me, ObjectAddress::relation(fk.ref_index), DepType::Normal);
                }
            }
        }
        _ => {}
    }
}

/// A foreign key that references a partitioned table depends on every partition below it, as PG records
/// the constraint's dependency on each partition its rows can point into (PG `addFkRecurseReferenced`).
/// PGArbor keeps one row per foreign key, so these edges stand in for the per-partition rows; see
/// `contracts/amendments/fk-referenced-partitions.md`.
pub(super) fn derive_referenced_partitions(data: &CatalogData, out: &mut Vec<DepEntry>) {
    let mut children: HashMap<Oid, Vec<Oid>> = HashMap::new();
    for r in data.relations.values() {
        if let Some((parent, _)) = &r.partition_of {
            children.entry(*parent).or_default().push(r.oid);
        }
    }
    for c in data.constraints.values() {
        let Some(fk) = c.fk.as_ref() else { continue };
        // The copies on partitions of a referencing table are not the constraint the user wrote.
        if c.parent != 0 || !matches!(c.kind, ConstraintKind::ForeignKey) {
            continue;
        }
        let me = ObjectAddress::constraint(c.oid);
        let mut seen: HashSet<Oid> = HashSet::new();
        let mut todo = vec![fk.ref_table];
        while let Some(t) = todo.pop() {
            for &p in children.get(&t).map(Vec::as_slice).unwrap_or(&[]) {
                if seen.insert(p) {
                    push(out, me, ObjectAddress::relation(p), DepType::Normal);
                    todo.push(p);
                }
            }
        }
    }
}

pub(super) fn derive_type(snapshot: &CatalogSnapshot, t: &TypeObj, out: &mut Vec<DepEntry>) {
    let me = ObjectAddress::type_(t.oid);
    push(out, me, ObjectAddress::namespace(t.namespace), DepType::Normal);
    if t.array_type != 0 {
        push(out, ObjectAddress::type_(t.array_type), me, DepType::Internal);
    }
    if let TypeDef::Domain { base, default, collation, .. } = &t.def {
        push(out, me, ObjectAddress::type_(base.oid), DepType::Normal);
        if *collation != 0 && snapshot.user_collation(*collation).is_some() {
            push(out, me, ObjectAddress::new(ObjClass::Collation, *collation), DepType::Normal);
        }
        if let Some(d) = default {
            push_expr_normal(out, me, d);
        }
        // A domain writes, sends and analyzes with its base type's functions.
        if let Some(b) = crate::vrel::pg_type::base_of_domain(snapshot, base.oid) {
            for f in [b.output, b.send, b.analyze] {
                if f != 0 {
                    push(out, me, ObjectAddress::proc(f), DepType::Normal);
                }
            }
        }
    }
    match &t.def {
        TypeDef::Range(r) => {
            push(out, me, ObjectAddress::type_(r.subtype), DepType::Normal);
            push(out, me, ObjectAddress::new(ObjClass::OpClass, r.opclass), DepType::Normal);
            if r.collation != 0 {
                push(out, me, ObjectAddress::new(ObjClass::Collation, r.collation), DepType::Normal);
            }
            for f in [r.canonical, r.subdiff] {
                if f != 0 {
                    push(out, me, ObjectAddress::proc(f), DepType::Normal);
                }
            }
            push_constructors(out, me, &r.constructors);
        }
        TypeDef::Multirange { range, constructors } => {
            push(out, me, ObjectAddress::type_(*range), DepType::Internal);
            push_constructors(out, me, constructors);
        }
        TypeDef::Base(b) => {
            for f in [b.input, b.output, b.receive, b.send, b.typmod_in, b.typmod_out, b.analyze, b.subscript] {
                if f != 0 {
                    push(out, me, ObjectAddress::proc(f), DepType::Normal);
                }
            }
            if b.elem != 0 {
                push(out, me, ObjectAddress::type_(b.elem), DepType::Normal);
            }
        }
        TypeDef::Enum { .. } | TypeDef::Domain { .. } | TypeDef::Shell => {}
    }
}

/// Constructor functions belong to the type they build.
fn push_constructors(out: &mut Vec<DepEntry>, of: ObjectAddress, constructors: &[Oid]) {
    for f in constructors {
        push(out, ObjectAddress::proc(*f), of, DepType::Internal);
    }
}

pub(super) fn derive_function(f: &Function, out: &mut Vec<DepEntry>) {
    let me = ObjectAddress::proc(f.oid);
    push(out, me, ObjectAddress::namespace(f.namespace), DepType::Normal);
    for e in &f.extensions {
        // Not `push`: the built-in `plpgsql` extension has a low OID but is not pinned.
        let referenced = ObjectAddress::new(ObjClass::Extension, *e);
        out.push(DepEntry { dependent: me, referenced, deptype: DepType::AutoExtension });
    }
    for a in &f.args {
        push(out, me, ObjectAddress::type_(a.type_oid), DepType::Normal);
        if let Some(d) = &a.default {
            push_expr_normal(out, me, d);
        }
    }
    if f.ret != 0 {
        push(out, me, ObjectAddress::type_(f.ret), DepType::Normal);
    }
    push(out, me, ObjectAddress::new(ObjClass::Language, f.language), DepType::Normal);
    if f.support != 0 {
        push(out, me, ObjectAddress::proc(f.support), DepType::Normal);
    }
    for d in &f.depends_on {
        push(out, me, *d, DepType::Normal);
    }
    if let Some(b) = &f.sql_body {
        push_expr_normal(out, me, b);
    }
}

/// Edges of the languages, and the membership of the preinstalled extension `plpgsql`.
pub(super) fn derive_languages(snapshot: &CatalogSnapshot, out: &mut Vec<DepEntry>) {
    for l in snapshot.languages() {
        let me = ObjectAddress::new(ObjClass::Language, l.oid);
        for f in [l.call_handler, l.inline_handler, l.validator] {
            if f != 0 {
                push(out, me, ObjectAddress::proc(f), DepType::Normal);
            }
        }
    }
    let plpgsql = ObjectAddress::new(ObjClass::Extension, crate::builtin::EXTENSION_PLPGSQL);
    if snapshot.builtin_dropped(plpgsql.oid) {
        return;
    }
    push(out, ObjectAddress::new(ObjClass::Language, crate::builtin::LANG_PLPGSQL), plpgsql, DepType::Extension);
    for f in crate::builtin::PLPGSQL_HANDLERS {
        push(out, ObjectAddress::proc(f), plpgsql, DepType::Extension);
    }
}

/// Edges of the extensibility objects (amendment pgarbor-catalog-09), PG `makeOperatorDependencies`,
/// `AggregateCreate`, `CreateOpFamily`/`DefineOpClass`/`storeOperators`/`storeProcedures`,
/// `CastCreate`, `ConversionCreate`, `CollationCreate`, `InsertExtensionTuple` + `recordDependencyOnCurrentExtension`.
pub(super) fn derive_ext(snapshot: &CatalogSnapshot, e: &ExtObject, out: &mut Vec<DepEntry>) {
    let proc = ObjectAddress::proc;
    let opr = |o: Oid| ObjectAddress::new(ObjClass::Operator, o);
    match e {
        // Entries of a dropped schema are removed when the statement finishes.
        ExtObject::DefaultAcl(_) | ExtObject::DependEdits(_) | ExtObject::BuiltinOperatorLink(_) => {}
        ExtObject::Publication(_) | ExtObject::Subscription(_) => {}
        // PG `publication_add_relation`: the row goes with its publication or its table; the columns
        // of the column list and what the row filter names block a DROP, or take the row under CASCADE.
        ExtObject::PublicationRel(p) => {
            let me = ObjectAddress::new(ObjClass::PublicationRel, p.oid);
            push(out, me, ObjectAddress::new(ObjClass::Publication, p.publication), DepType::Auto);
            push(out, me, ObjectAddress::relation(p.relid), DepType::Auto);
            for attnum in p.columns.iter().flatten() {
                push(out, me, ObjectAddress::column(p.relid, *attnum), DepType::Normal);
            }
            let own = |d: &ObjectAddress| d.class == ObjClass::Relation && d.oid == p.relid && d.sub_id == 0;
            for d in p.qual.iter().flat_map(|q| &q.depends_on).filter(|d| !own(d)) {
                push(out, me, *d, DepType::Normal);
            }
        }
        ExtObject::PublicationSchema(p) => {
            let me = ObjectAddress::new(ObjClass::PublicationNamespace, p.oid);
            push(out, me, ObjectAddress::new(ObjClass::Publication, p.publication), DepType::Auto);
            push(out, me, ObjectAddress::namespace(p.schema), DepType::Auto);
        }
        ExtObject::Operator(o) => {
            let me = opr(o.oid);
            push(out, me, ObjectAddress::namespace(o.namespace), DepType::Normal);
            for t in [o.left, o.right, o.result] {
                if t != 0 {
                    push(out, me, ObjectAddress::type_(t), DepType::Normal);
                }
            }
            for f in [o.proc, o.restrict, o.join] {
                if f != 0 {
                    push(out, me, proc(f), DepType::Normal);
                }
            }
        }
        ExtObject::Aggregate(a) => {
            let me = proc(a.fnoid);
            for f in [a.transfn, a.finalfn, a.combinefn, a.serialfn, a.deserialfn, a.mtransfn, a.minvtransfn, a.mfinalfn] {
                if f != 0 {
                    push(out, me, proc(f), DepType::Normal);
                }
            }
            if a.sortop != 0 {
                push(out, me, opr(a.sortop), DepType::Normal);
            }
            for t in [a.transtype, a.mtranstype] {
                if t != 0 {
                    push(out, me, ObjectAddress::type_(t), DepType::Normal);
                }
            }
        }
        ExtObject::OpFamily(f) => {
            let me = ObjectAddress::new(ObjClass::OpFamily, f.oid);
            push(out, me, ObjectAddress::new(ObjClass::AccessMethod, f.method), DepType::Auto);
            push(out, me, ObjectAddress::namespace(f.namespace), DepType::Normal);
            for m in &f.operators {
                let dep = ObjectAddress::new(ObjClass::AmOp, m.oid);
                let hard = m.opclass != 0;
                push(out, dep, opr(m.operator), if hard { DepType::Normal } else { DepType::Auto });
                if hard {
                    push(out, dep, ObjectAddress::new(ObjClass::OpClass, m.opclass), DepType::Internal);
                } else {
                    push(out, dep, me, DepType::Auto);
                }
                if m.sortfamily != 0 {
                    push(out, dep, ObjectAddress::new(ObjClass::OpFamily, m.sortfamily), DepType::Normal);
                }
            }
            for m in &f.procs {
                let dep = ObjectAddress::new(ObjClass::AmProc, m.oid);
                let hard = m.opclass != 0;
                push(out, dep, proc(m.proc), if hard { DepType::Normal } else { DepType::Auto });
                if hard {
                    push(out, dep, ObjectAddress::new(ObjClass::OpClass, m.opclass), DepType::Internal);
                } else {
                    push(out, dep, me, DepType::Auto);
                }
            }
        }
        ExtObject::OpClass(c) => {
            let me = ObjectAddress::new(ObjClass::OpClass, c.oid);
            push(out, me, ObjectAddress::namespace(c.namespace), DepType::Normal);
            push(out, me, ObjectAddress::new(ObjClass::OpFamily, c.family), DepType::Auto);
            push(out, me, ObjectAddress::type_(c.input_type), DepType::Normal);
            if c.key_type != 0 {
                push(out, me, ObjectAddress::type_(c.key_type), DepType::Normal);
            }
        }
        ExtObject::Cast(c) => {
            let me = ObjectAddress::new(ObjClass::Cast, c.oid);
            push(out, me, ObjectAddress::type_(c.source), DepType::Normal);
            push(out, me, ObjectAddress::type_(c.target), DepType::Normal);
            if c.func != 0 {
                push(out, me, proc(c.func), DepType::Normal);
            }
            // A function whose argument or result only reaches the cast's types through another
            // cast depends on that cast too (PG `CastCreate`'s `incastid` / `outcastid`).
            if let Some(f) = snapshot.function(c.func) {
                let into = f.in_arg_types().first().map(|&arg| (c.source, arg));
                for (from, to) in into.into_iter().chain([(f.ret, c.target)]) {
                    if let Some(via) = snapshot.user_casts().find(|v| v.source == from && v.target == to) {
                        push(out, me, ObjectAddress::new(ObjClass::Cast, via.oid), DepType::Normal);
                    }
                }
            }
        }
        ExtObject::EventTrigger(t) => {
            let me = ObjectAddress::new(ObjClass::EventTrigger, t.oid);
            push(out, me, proc(t.func), DepType::Normal);
        }
        // A built-in routine depends on nothing that can be dropped.
        ExtObject::BuiltinSchemaAcl(_) | ExtObject::BuiltinObjectAcl(_) => {}
        ExtObject::BuiltinRoutineAcl(_) | ExtObject::DroppedBuiltin(_) => {}
        // PG `changeDependencyFor`: a pinned object moved out of a pinned schema starts to depend on the new one.
        ExtObject::BuiltinNamed(b) => {
            if b.namespace != crate::builtin::PG_CATALOG_NAMESPACE {
                let class = if b.family { ObjClass::OpFamily } else { ObjClass::OpClass };
                push(out, ObjectAddress::new(class, b.oid), ObjectAddress::namespace(b.namespace), DepType::Normal);
            }
        }
        // Removed with the relation (`CatalogTxn::remove`).
        ExtObject::TypeAcl(_) | ExtObject::BuiltinRelationAcl(_) => {}
        ExtObject::RoleSetting(_) => {}
        ExtObject::ForeignDataWrapper(w) => {
            let me = ObjectAddress::new(ObjClass::ForeignDataWrapper, w.oid);
            for f in [w.handler, w.validator] {
                if f != 0 {
                    push(out, me, proc(f), DepType::Normal);
                }
            }
        }
        ExtObject::ForeignServer(s) => {
            let me = ObjectAddress::new(ObjClass::ForeignServer, s.oid);
            push(out, me, ObjectAddress::new(ObjClass::ForeignDataWrapper, s.wrapper), DepType::Normal);
        }
        ExtObject::UserMapping(m) => {
            let me = ObjectAddress::new(ObjClass::UserMapping, m.oid);
            push(out, me, ObjectAddress::new(ObjClass::ForeignServer, m.server), DepType::Normal);
        }
        ExtObject::AccessMethod(a) => {
            let me = ObjectAddress::new(ObjClass::AccessMethod, a.oid);
            push(out, me, proc(a.handler), DepType::Normal);
        }
        ExtObject::Conversion(c) => {
            let me = ObjectAddress::new(ObjClass::Conversion, c.oid);
            push(out, me, ObjectAddress::namespace(c.namespace), DepType::Normal);
            push(out, me, proc(c.proc), DepType::Normal);
        }
        ExtObject::Collation(c) => {
            let me = ObjectAddress::new(ObjClass::Collation, c.oid);
            push(out, me, ObjectAddress::namespace(c.namespace), DepType::Normal);
        }
        ExtObject::TsConfig(c) => {
            let me = ObjectAddress::new(ObjClass::TsConfig, c.oid);
            push(out, me, ObjectAddress::namespace(c.namespace), DepType::Normal);
            let dictionaries: std::collections::BTreeSet<_> = c.mappings.values().flatten().copied().collect();
            for dictionary in dictionaries {
                push(out, me, ObjectAddress::new(ObjClass::TsDictionary, dictionary), DepType::Normal);
            }
            if c.parser >= pgarbor_common::FIRST_NORMAL_OID {
                push(out, me, ObjectAddress::new(ObjClass::TsParser, c.parser), DepType::Normal);
            }
        }
        ExtObject::TsDict(d) => {
            let me = ObjectAddress::new(ObjClass::TsDictionary, d.oid);
            push(out, me, ObjectAddress::namespace(d.namespace), DepType::Normal);
            if d.template >= pgarbor_common::FIRST_NORMAL_OID {
                push(out, me, ObjectAddress::new(ObjClass::TsTemplate, d.template), DepType::Normal);
            }
        }
        ExtObject::TsParser(p) => {
            let me = ObjectAddress::new(ObjClass::TsParser, p.oid);
            push(out, me, ObjectAddress::namespace(p.namespace), DepType::Normal);
        }
        ExtObject::TsTemplate(t) => {
            let me = ObjectAddress::new(ObjClass::TsTemplate, t.oid);
            push(out, me, ObjectAddress::namespace(t.namespace), DepType::Normal);
        }
        ExtObject::Statistic(s) => {
            let me = ObjectAddress::new(ObjClass::Statistic, s.oid);
            for key in &s.keys {
                push(out, me, ObjectAddress::column(s.relation, *key), DepType::Auto);
            }
            // PG `CreateStatistics`: with expressions only, the object also hangs off the table itself.
            if s.keys.is_empty() {
                push(out, me, ObjectAddress::relation(s.relation), DepType::Auto);
            }
            for d in s.exprs.iter().flat_map(|e| &e.depends_on) {
                let own = d.class == ObjClass::Relation && d.oid == s.relation;
                push(out, me, *d, if own { DepType::Auto } else { DepType::Normal });
            }
            push(out, me, ObjectAddress::namespace(s.namespace), DepType::Normal);
        }
        // `derive_language` covers the builtin languages too.
        ExtObject::Language(_) => {}
        ExtObject::Transform(t) => {
            let me = ObjectAddress::new(ObjClass::Transform, t.oid);
            push(out, me, ObjectAddress::new(ObjClass::Language, t.language), DepType::Normal);
            push(out, me, ObjectAddress::type_(t.type_oid), DepType::Normal);
            for f in [t.from_sql, t.to_sql] {
                if f != 0 {
                    push(out, me, proc(f), DepType::Normal);
                }
            }
        }
        ExtObject::Extension(x) => {
            let me = ObjectAddress::new(ObjClass::Extension, x.oid);
            push(out, me, ObjectAddress::namespace(x.namespace), DepType::Normal);
            for r in &x.requires {
                push(out, me, ObjectAddress::new(ObjClass::Extension, *r), DepType::Normal);
            }
            for m in &x.members {
                push(out, *m, me, DepType::Extension);
            }
            for m in &x.auto_dependents {
                push(out, *m, me, DepType::AutoExtension);
            }
        }
    }
}
