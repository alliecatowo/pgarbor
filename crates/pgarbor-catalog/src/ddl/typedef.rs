//! User-defined types: enums, domains, composite types. Lease CAT-18. PG sources:
//! `commands/typecmds.c` (`DefineEnum`, `DefineDomain`, `AlterDomain*`, `DefineCompositeType`,
//! `AlterEnum`, `RenameType`, `AlterTypeNamespace`, `AlterTypeOwner`), `catalog/pg_enum.c`
//! (`EnumValuesCreate`, `AddEnumLabel`, `RenameEnumLabel`, `RenumberEnumType`), `catalog/pg_type.c`
//! (`TypeCreate`, `moveArrayTypeName`), `commands/tablecmds.c` (`DefineRelation` for composites).
//!
//! Type name space: types, domains, enums, relation rowtypes and ALL array types share one
//! (namespace, typname) space -> `ddl::common::resolve_type_name_clash` before creating
//! (42710 `type "x" already exists`; an auto array type in the way is renamed, oracle-verified).
//! Every type gets an array type (`TypeObj::array_type`, name `naming::choose_array_type_name`
//! stored in `array_type_name` only when non-canonical).
//!
//! ## Enums
//! `create_enum`: label validation - each label at most 63 bytes (42602
//! `errors::invalid_enum_label`, DETAIL `Labels must be 63 bytes or less.`); EMPTY labels are accepted (oracle: `create type e as enum ('')`
//! works); duplicate labels in the list -> 23505 `duplicate key value violates unique constraint
//! "pg_enum_typid_label_index"` DETAIL `Key (enumtypid, enumlabel)=(<type oid>, a) already exists.`
//! (PG relies on the unique index; replicate exactly). `sort_order` = 1, 2, 3, ... as f32; each label
//! gets its own `new_oid`.
//! `add_enum_value(type, label, position, if_not_exists)`: type must be an enum (42809 `"t" is not
//! an enum`: `errors::not_an_enum`), label length rule, existing label -> 42710
//! `errors::enum_label_already_exists` (NOTICE `..., skipping` + `Ok(false)` with `if_not_exists`);
//! position `Append` -> `max(sort_order) + 1` (1 when the enum is empty); `Before(x)`/`After(x)`: x must
//! exist (22023 `errors::not_an_existing_enum_label`); PG `AddEnumLabel`: let `nbr` be x's index and
//! `other` the adjacent label on the requested side; no `other` below -> `nbr.sort_order - 1`; no
//! `other` above -> `nbr.sort_order + 1`; otherwise the f32 midpoint `(nbr + other) / 2` computed in
//! f32; if the midpoint equals either neighbour (precision exhausted) renumber ALL labels 1.0..n
//! (`RenumberEnumType`) and retry. Oracle: labels `''(1), a(2)`, `add value 'z' before 'a'` ->
//! sort order 1.5; `add value 'ab' after 'a'` (a last) -> 3. Labels are kept sorted by `sort_order`.
//! `rename_enum_value(type, old, new)`: old must exist (22023 `"x" is not an existing enum label`),
//! new must not (42710 `enum label "b" already exists`), new length rule.
//!
//! ## Domains
//! `create_domain`: base type must exist (binder); base cannot be a pseudo-type (42804? PG:
//! `"x" is not a valid base type for a domain` 42804) or another domain's... (domains over domains
//! are allowed). Constraint naming (oracle PG 18.6): CHECKs `d_check`, `d_check1`, ... via
//! `naming::choose_constraint_name(ns, domain, None, "check")`; NOT NULL `d_not_null`; explicit names
//! kept. Domain constraints are `Constraint{domain = type oid, table = 0}`; `TypeDef::Domain.not_null`
//! mirrors the NOT NULL constraint. `typcollation` = explicit COLLATE or the base type's (only for
//! collatable bases; else 42804 `collations are not supported by type integer`).
//! `NOT VALID` domain CHECK -> `validated = false`.
//! `alter_domain_default(domain, Option<StoredExpr>)`, `alter_domain_not_null(domain, set)` (SET NOT NULL
//! on a domain used in tables queues a validation: `FollowUp::ValidateNotNull` is table/column
//! specific, so the catalog returns the list of (table, attnum) columns of this domain type via
//! `domain_columns` and the executor validates: PG error 23502 `column "c" of table "t" contains
//! null values`), `add_domain_constraint`, `drop_domain_constraint(domain, name, missing_ok,
//! behavior)` (42704 `constraint "nosuch" of domain "d" does not exist`; skipping NOTICE
//! `constraint "nosuch" of domain "d" does not exist, skipping`),
//! `rename_domain_constraint`, `validate_domain_constraint`. Duplicate constraint name on one domain ->
//! 42710 `constraint "c3" for domain "d" already exists`. A non-domain target ->
//! 42809 `e is not a domain` (`errors::not_a_domain`, unquoted).
//!
//! ## Composite types
//! `create_composite`: a `Relation{kind: CompositeType, columns, rowtype, array_type}` (no storage,
//! no system columns). Column rules as CREATE TABLE (names unique, <= 1600, not pseudo-types);
//! no defaults/constraints.
//! `ALTER TYPE c ADD/DROP/RENAME ATTRIBUTE` and `ALTER ATTRIBUTE ... TYPE` are
//! `alter_table::{add_column, drop_column, rename_column, alter_column_type}` on the composite's
//! relation OID. ALTER ATTRIBUTE ... TYPE is refused while a table column stores the composite type:
//! 0A000 `cannot alter type "c" because column "u.c" uses it`. ADD/DROP ATTRIBUTE work with stored
//! rows: once an attribute is dropped, `FollowUp::ConformComposite` keeps every stored value at full
//! width. RENAME ATTRIBUTE needs no check. `DROP TYPE c` with `u(c c)` present -> 2BP01 `cannot drop type c
//! because other objects depend on it` DETAIL `column c of table u depends on type c`.
//!
//! ## Renaming / moving / owner
//! `rename_type`, `set_type_schema`, `alter_type_owner` apply to enum/domain `TypeObj`s; for a
//! relation rowtype OID they delegate to the relation functions (ALTER TYPE on a table rowtype is
//! 42809 `"t" is a table's row type` HINT `Use ALTER TABLE instead.`; composite types OK).
//! Renaming re-chooses the array type name (`array_type_name` reset/recomputed after moving a
//! clashing array out of the way, PG `RenameTypeInternal`). Owner change rewrites the ACL
//! (`acl::aclnewowner`) and requires CREATE on the schema for the new owner. `SET SCHEMA` checks the
//! target schema for name clashes of the type and its array. Stored expressions mentioning the
//! type are rewritten through `ExprRewriter` (`NameChange::Type`).
use super::common::MAX_COLUMNS;
use super::spec::*;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::*;
use crate::naming;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::context::TypeEnv;
use std::cmp::Ordering;
use std::collections::HashSet;

/// Maximum enum label length in bytes (`NAMEDATALEN - 1`).
const MAX_ENUM_LABEL_BYTES: usize = 63;

/// Where `ALTER TYPE ... ADD VALUE` puts the new label.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnumPosition {
    /// After the current last label.
    Append,
    Before(String),
    After(String),
}

// ---------------------------------------------------------------------------------------------
// Private pure helpers
// ---------------------------------------------------------------------------------------------

/// PG `EnumValuesCreate` / `AddEnumLabel` length rule: 42602 `invalid enum label`.
fn check_label_len(label: &str) -> Result<()> {
    if label.len() > MAX_ENUM_LABEL_BYTES {
        Err(errors::invalid_enum_label(label))
    } else {
        Ok(())
    }
}

/// Order enum labels by `enumsortorder` (PG `sort_order_cmp`).
fn cmp_sort_order(a: &EnumLabelDef, b: &EnumLabelDef) -> Ordering {
    a.sort_order.partial_cmp(&b.sort_order).unwrap_or(Ordering::Equal)
}

/// Result of the neighbour search of PG `AddEnumLabel`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum EnumSlot {
    /// Use this `enumsortorder` for the new label.
    Order(f32),
    /// The f32 midpoint collided with a neighbour: renumber everything (`RenumberEnumType`) and retry.
    Renumber,
}

/// The sort-order choice of PG `AddEnumLabel` over labels already sorted by `sort_order`.
fn compute_enum_slot(labels: &[EnumLabelDef], position: &EnumPosition) -> Result<EnumSlot> {
    let (neighbor, after) = match position {
        EnumPosition::Append => {
            let o = match labels.last() {
                Some(l) => l.sort_order + 1.0,
                None => 1.0,
            };
            return Ok(EnumSlot::Order(o));
        }
        EnumPosition::Before(n) => (n, false),
        EnumPosition::After(n) => (n, true),
    };
    let idx = labels
        .iter()
        .position(|l| l.label == *neighbor)
        .ok_or_else(|| errors::not_an_existing_enum_label(neighbor))?;
    let nbr = labels[idx].sort_order;
    let other: isize = idx as isize + if after { 1 } else { -1 };
    if other < 0 {
        return Ok(EnumSlot::Order(nbr - 1.0));
    }
    let other = other as usize;
    if other >= labels.len() {
        return Ok(EnumSlot::Order(nbr + 1.0));
    }
    let other_order = labels[other].sort_order;
    // The midpoint is computed (and rounded) in f32, exactly like PG's volatile float4.
    let midpoint: f32 = nbr.midpoint(other_order);
    if midpoint == nbr || midpoint == other_order {
        Ok(EnumSlot::Renumber)
    } else {
        Ok(EnumSlot::Order(midpoint))
    }
}

/// `Some(name)` only when `chosen` differs from the canonical array type name of `type_name`.
pub(super) fn non_canonical_array_name(type_name: &str, chosen: String) -> Option<String> {
    if chosen == naming::array_type_name(type_name) {
        None
    } else {
        Some(chosen)
    }
}

/// `expr` depends on the catalog object (`class`, `oid`).
fn expr_mentions(e: &StoredExpr, class: ObjClass, oid: Oid) -> bool {
    e.depends_on.iter().any(|d| d.class == class && d.oid == oid)
}

/// Build the attribute list of a composite type (PG `DefineRelation` + `CheckAttributeNamesTypes`
/// for `RELKIND_COMPOSITE_TYPE`: system column names ARE allowed).
fn composite_columns(env: &CatalogEnv, attrs: &[ColumnSpec]) -> Result<Vec<Column>> {
    if attrs.len() > MAX_COLUMNS {
        return Err(errors::too_many_columns());
    }
    let mut seen: HashSet<&str> = HashSet::with_capacity(attrs.len());
    for a in attrs {
        if !seen.insert(a.name.as_str()) {
            return Err(errors::column_specified_more_than_once(&a.name));
        }
    }
    let mut cols = Vec::with_capacity(attrs.len());
    for (i, a) in attrs.iter().enumerate() {
        let info = env
            .type_info(a.type_id.oid)
            .ok_or_else(|| errors::cache_lookup_failed("type", a.type_id.oid))?;
        if info.is_pseudo() {
            return Err(errors::column_has_pseudo_type(
                &a.name,
                &pgarbor_types::names::display_name(env, a.type_id.oid),
            ));
        }
        if info.is_array()
            && let Some(elem) = env.type_info(info.elem)
                && elem.is_pseudo() {
                    return Err(errors::column_has_pseudo_type(
                        &a.name,
                        &pgarbor_types::names::display_name(env, info.elem),
                    ));
                }
        let collation = match a.collation {
            Some(c) => {
                if c != 0 && info.collation == 0 {
                    return Err(PgError::new(
                        SqlState::DATATYPE_MISMATCH,
                        format!(
                            "collations are not supported by type {}",
                            pgarbor_types::names::display_name(env, a.type_id.oid)
                        ),
                    ));
                }
                c
            }
            None => info.collation,
        };
        let mut col = Column::new((i + 1) as i16, a.name.clone(), a.type_id, collation);
        col.ndims = a.ndims;
        cols.push(col);
    }
    Ok(cols)
}

/// What an `ALTER TYPE` target OID turned out to be.
enum Alterable {
    /// An enum or domain.
    Obj(Box<TypeObj>),
    /// A free-standing composite type: the relation OID.
    Composite(Oid),
}

impl<'a> CatalogTxn<'a> {
    // -----------------------------------------------------------------------------------------
    // Private helpers
    // -----------------------------------------------------------------------------------------

    /// `format_type_be` of a type OID (schema-qualified when not visible).
    fn type_name_for_msg(&mut self, oid: Oid) -> Result<String> {
        let env = self.env()?;
        Ok(pgarbor_types::names::display_name(&env, oid))
    }

    /// `resolve_type_name_clash` as used by CREATE TYPE/DOMAIN: PG's `DefineEnum`/`DefineDomain`/
    /// `DefineCompositeType` raise a plain `type "x" already exists` (the relation HINT belongs to
    /// `heap_create_with_catalog` only).
    pub(super) fn check_type_name_free(&mut self, ns: Oid, name: &str) -> Result<()> {
        self.resolve_type_name_clash(ns, name).map_err(|mut e| {
            if e.sqlstate == SqlState::DUPLICATE_OBJECT {
                e.hint = None;
            }
            e
        })
    }

    /// Enum target of `ALTER TYPE ... ADD/RENAME VALUE` (PG `checkEnumOwner`): kind check, then owner.
    fn enum_for_alter(&mut self, ty: Oid) -> Result<TypeObj> {
        let found: Option<TypeObj> = self.data.types.get(&ty).filter(|t| t.is_enum()).cloned();
        match found {
            Some(t) => {
                self.require_owner(&ObjectAddress::type_(ty))?;
                Ok(t)
            }
            None => {
                let name = self.type_name_for_msg(ty)?;
                Err(errors::not_an_enum(&name))
            }
        }
    }

    /// Domain target of `ALTER DOMAIN` (PG `checkDomainOwner`): kind check, then owner.
    fn domain_for_alter(&mut self, ty: Oid) -> Result<TypeObj> {
        let found: Option<TypeObj> = self.data.types.get(&ty).filter(|t| t.is_domain()).cloned();
        match found {
            Some(t) => {
                self.require_owner(&ObjectAddress::type_(ty))?;
                Ok(t)
            }
            None => {
                let name = self.type_name_for_msg(ty)?;
                Err(errors::not_a_domain(&name))
            }
        }
    }

    /// Classify the target of ALTER TYPE RENAME / SET SCHEMA / OWNER (PG's checks on table row types
    /// and array types).
    fn alterable_type(&mut self, ty: Oid) -> Result<Alterable> {
        if let Some(t) = self.data.types.get(&ty) {
            return Ok(Alterable::Obj(Box::new(t.clone())));
        }
        let row = self.data.relations.values().find(|r| r.rowtype != 0 && r.rowtype == ty).map(|r| (r.oid, r.kind));
        if let Some((rel, kind)) = row {
            if kind == RelKind::CompositeType {
                return Ok(Alterable::Composite(rel));
            }
            let name = self.type_name_for_msg(ty)?;
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("{name} is a table's row type"))
                .with_hint("Use ALTER TABLE instead."));
        }
        let elem = self
            .data
            .types
            .values()
            .find(|t| t.array_type != 0 && t.array_type == ty)
            .map(|t| t.oid)
            .or_else(|| self.data.relations.values().find(|r| r.array_type != 0 && r.array_type == ty).map(|r| r.rowtype));
        if let Some(elem) = elem {
            let an = self.type_name_for_msg(ty)?;
            let en = self.type_name_for_msg(elem)?;
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("cannot alter array type {an}"))
                .with_hint(format!("You can alter type {en}, which will alter the array type as well.")));
        }
        if ty < pgarbor_common::FIRST_NORMAL_OID {
            let name = self.type_name_for_msg(ty)?;
            return Err(errors::cannot_rename_system_object(&name));
        }
        Err(errors::cache_lookup_failed("type", ty))
    }

    /// Store one domain constraint row.
    fn put_domain_constraint(
        &mut self,
        domain: Oid,
        ns: Oid,
        name: String,
        kind: ConstraintKind,
        check: Option<StoredExpr>,
        validated: bool,
    ) -> Result<Oid> {
        let oid = self.new_oid()?;
        let con = Constraint {
            oid,
            name,
            namespace: ns,
            kind,
            table: 0,
            domain,
            columns: Vec::new(),
            index: 0,
            deferrable: false,
            initially_deferred: false,
            validated,
            enforced: true,
            is_local: true,
            inh_count: 0,
            exclusion_ops: Vec::new(),
            detached: false,
            referenced_side: false,
            no_inherit: false,
            period: false,
            fk: None,
            check,
            parent: 0,
            triggers: Vec::new(),
        };
        self.put(CatalogObject::Constraint(con))?;
        self.record_created(ObjectAddress::constraint(oid));
        Ok(oid)
    }

    /// Is `name` already used by a constraint of `domain`?
    fn domain_constraint_named(&self, domain: Oid, name: &str) -> Option<Constraint> {
        self.data.constraints.values().find(|c| c.domain == domain && c.name == name).cloned()
    }

    /// Re-deparse every stored expression that depends on `target` (module docs: `NameChange`).
    /// Call AFTER the rename/move was written so `env` shows the new names.
    fn rowtype_schema_name(&mut self, rel: Oid) -> Result<String> {
        let schema = match self.data.relations.get(&rel) {
            Some(r) => r.namespace,
            None => return Err(errors::cache_lookup_failed("relation", rel)),
        };
        self.schema_name(schema)
    }

    fn rewrite_dependent_exprs(
        &mut self,
        target: ObjectAddress,
        change: &NameChange,
        rewriter: &dyn ExprRewriter,
    ) -> Result<()> {
        let env = self.env()?;
        let hit = |e: &StoredExpr| expr_mentions(e, target.class, target.oid);

        let rel_oids: Vec<Oid> = self
            .data
            .relations
            .values()
            .filter(|r| {
                r.view.as_ref().is_some_and(|v| hit(&v.query))
                    || r.columns.iter().any(|c| c.default.as_ref().is_some_and(|d| hit(&d.expr)))
            })
            .map(|r| r.oid)
            .collect();
        for oid in rel_oids {
            self.update_relation(oid, |r| {
                if let Some(v) = r.view.as_mut()
                    && hit(&v.query) {
                        let new = rewriter.rewrite(&v.query, change, &env)?;
                        v.query = new;
                    }
                for c in r.columns.iter_mut() {
                    if let Some(d) = c.default.as_mut()
                        && hit(&d.expr) {
                            let new = rewriter.rewrite(&d.expr, change, &env)?;
                            d.expr = new;
                        }
                }
                Ok(())
            })?;
        }

        let con_oids: Vec<Oid> = self
            .data
            .constraints
            .values()
            .filter(|c| c.check.as_ref().is_some_and(&hit))
            .map(|c| c.oid)
            .collect();
        for oid in con_oids {
            self.update_constraint(oid, |c| {
                if let Some(e) = c.check.as_mut() {
                    let new = rewriter.rewrite(e, change, &env)?;
                    *e = new;
                }
                Ok(())
            })?;
        }

        let type_oids: Vec<Oid> = self
            .data
            .types
            .values()
            .filter(|t| matches!(&t.def, TypeDef::Domain { default: Some(e), .. } if hit(e)))
            .map(|t| t.oid)
            .collect();
        for oid in type_oids {
            self.update_type(oid, |t| {
                if let TypeDef::Domain { default: Some(e), .. } = &mut t.def {
                    let new = rewriter.rewrite(e, change, &env)?;
                    *e = new;
                }
                Ok(())
            })?;
        }

        let idx_oids: Vec<Oid> = self
            .data
            .indexes
            .values()
            .filter(|i| {
                i.predicate.as_ref().is_some_and(&hit) || i.keys.iter().any(|k| k.expr.as_ref().is_some_and(&hit))
            })
            .map(|i| i.oid)
            .collect();
        for oid in idx_oids {
            self.update_index(oid, |i| {
                if let Some(e) = i.predicate.as_mut()
                    && hit(&*e) {
                        let new = rewriter.rewrite(e, change, &env)?;
                        *e = new;
                    }
                for k in i.keys.iter_mut() {
                    if let Some(e) = k.expr.as_mut()
                        && hit(&*e) {
                            let new = rewriter.rewrite(e, change, &env)?;
                            *e = new;
                        }
                }
                Ok(())
            })?;
        }

        let fn_oids: Vec<Oid> = self
            .data
            .functions
            .values()
            .filter(|f| {
                f.args.iter().any(|a| a.default.as_ref().is_some_and(&hit))
            })
            .map(|f| f.oid)
            .collect();
        for oid in fn_oids {
            self.update_function(oid, |f| {
                for a in f.args.iter_mut() {
                    if let Some(e) = a.default.as_mut()
                        && hit(&*e) {
                            let new = rewriter.rewrite(e, change, &env)?;
                            *e = new;
                        }
                }
                Ok(())
            })?;
        }
        self.rewrite_trigger_conditions(&hit, change, rewriter, &env)
    }

    // -----------------------------------------------------------------------------------------
    // Enums
    // -----------------------------------------------------------------------------------------

    /// CREATE TYPE ... AS ENUM. Returns the type OID.
    // CONTRACT
    pub fn create_enum(&mut self, spec: &CreateEnumSpec) -> Result<Oid> {
        let ns = spec.namespace;
        self.require_schema_create(ns)?;
        self.check_creatable_namespace(ns, &spec.name)?;
        self.check_type_name_free(ns, &spec.name)?;

        let oid = self.new_oid()?;
        let array_oid = self.new_oid()?;

        // EnumValuesCreate: every label is length-checked, then the batch insert hits the unique
        // index (enumtypid, enumlabel).
        for l in &spec.labels {
            check_label_len(l)?;
        }
        let mut seen: HashSet<&str> = HashSet::with_capacity(spec.labels.len());
        for l in &spec.labels {
            if !seen.insert(l.as_str()) {
                return Err(PgError::new(
                    SqlState::UNIQUE_VIOLATION,
                    "duplicate key value violates unique constraint \"pg_enum_typid_label_index\"",
                )
                .with_detail(format!("Key (enumtypid, enumlabel)=({oid}, {l}) already exists."))
                .with_table("pg_catalog", "pg_enum")
                .with_constraint("pg_enum_typid_label_index"));
            }
        }

        let snap = self.snapshot()?;
        let arr = naming::choose_array_type_name(&snap, ns, &spec.name, &[])?;

        let mut labels = Vec::with_capacity(spec.labels.len());
        for (i, l) in spec.labels.iter().enumerate() {
            let label_oid = self.new_oid()?;
            labels.push(EnumLabelDef { oid: label_oid, label: l.clone(), sort_order: (i + 1) as f32 });
        }

        let obj = TypeObj {
            oid,
            name: spec.name.clone(),
            namespace: ns,
            owner: spec.owner,
            array_type: array_oid,
            array_type_name: non_canonical_array_name(&spec.name, arr),
            def: TypeDef::Enum { labels },
            acl: None,
        };
        self.put(CatalogObject::Type(obj))?;
        self.record_created(ObjectAddress::type_(oid));
        Ok(oid)
    }

    /// ALTER TYPE ... ADD VALUE. `Ok(false)` when skipped by `if_not_exists`.
    // CONTRACT
    pub fn add_enum_value(&mut self, ty: Oid, label: &str, position: &EnumPosition, if_not_exists: bool) -> Result<bool> {
        let t = self.enum_for_alter(ty)?;
        let TypeDef::Enum { labels } = t.def else {
            return Err(PgError::internal("enum type without labels"));
        };
        check_label_len(label)?;
        if labels.iter().any(|l| l.label == label) {
            if if_not_exists {
                self.notice(errors::enum_label_already_exists_skipping(label));
                return Ok(false);
            }
            return Err(errors::enum_label_already_exists(label));
        }

        let mut labels = labels;
        labels.sort_by(cmp_sort_order);
        let mut renumbered = false;
        let order = loop {
            match compute_enum_slot(&labels, position)? {
                EnumSlot::Order(o) => break o,
                EnumSlot::Renumber => {
                    if renumbered {
                        return Err(PgError::internal("could not assign a sort order to the new enum label"));
                    }
                    // PG RenumberEnumType: 1.0 .. n in the current order, then start over.
                    for (i, l) in labels.iter_mut().enumerate() {
                        l.sort_order = (i + 1) as f32;
                    }
                    renumbered = true;
                }
            }
        };
        let oid = self.new_oid()?;
        labels.push(EnumLabelDef { oid, label: label.to_string(), sort_order: order });
        labels.sort_by(cmp_sort_order);
        self.update_type(ty, |t| {
            t.def = TypeDef::Enum { labels };
            Ok(())
        })?;
        Ok(true)
    }

    /// ALTER TYPE ... RENAME VALUE.
    // CONTRACT
    pub fn rename_enum_value(&mut self, ty: Oid, old: &str, new: &str) -> Result<()> {
        let t = self.enum_for_alter(ty)?;
        let TypeDef::Enum { labels } = t.def else {
            return Err(PgError::internal("enum type without labels"));
        };
        check_label_len(new)?;
        if !labels.iter().any(|l| l.label == old) {
            return Err(errors::not_an_existing_enum_label(old));
        }
        if labels.iter().any(|l| l.label == new) {
            return Err(errors::enum_label_already_exists(new));
        }
        self.update_type(ty, |t| {
            if let TypeDef::Enum { labels } = &mut t.def {
                for l in labels.iter_mut() {
                    if l.label == old {
                        l.label = new.to_string();
                    }
                }
            }
            Ok(())
        })
    }
}

#[path = "typedef_domain.rs"]
mod typedef_domain;
#[path = "typedef_alter.rs"]
mod typedef_alter;
pub use self::typedef_alter::{DomainCheck, domain_check_locks};

#[cfg(test)]
#[path = "typedef_tests.rs"]
mod tests;
