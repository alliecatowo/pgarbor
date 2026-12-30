//! Domain operations and dependent-relation locking extracted from `typedef`.
use super::*;
use crate::ownership;
use crate::snapshot::CatalogSnapshot;
use std::collections::{BTreeMap, BTreeSet};

impl<'a> CatalogTxn<'a> {
    // -----------------------------------------------------------------------------------------
    // Domains
    // -----------------------------------------------------------------------------------------

    /// CREATE DOMAIN. Returns the type OID.
    // CONTRACT
    pub fn create_domain(&mut self, spec: &CreateDomainSpec) -> Result<Oid> {
        let ns = spec.namespace;
        self.require_schema_create(ns)?;
        self.check_creatable_object_namespace(ns, &spec.name)?;
        self.check_type_name_free(ns, &spec.name)?;

        let env = self.env()?;
        let base_info = env
            .type_info(spec.base.oid)
            .ok_or_else(|| errors::cache_lookup_failed("type", spec.base.oid))?;
        if !matches!(base_info.typtype, b'b' | b'c' | b'd' | b'e' | b'r' | b'm') {
            return Err(PgError::new(
                SqlState::DATATYPE_MISMATCH,
                format!(
                    "\"{}\" is not a valid base type for a domain",
                    pgarbor_types::names::display_name(&env, spec.base.oid)
                ),
            ));
        }
        self.require_type_usage(spec.base.oid)?;
        let base_coll = base_info.collation;
        let collation = spec.collation.unwrap_or(base_coll);
        if collation != 0 && base_coll == 0 {
            return Err(PgError::new(
                SqlState::DATATYPE_MISMATCH,
                format!(
                    "collations are not supported by type {}",
                    pgarbor_types::names::display_name(&env, spec.base.oid)
                ),
            ));
        }

        // A domain over a domain inherits the base domain's default unless it gives its own.
        let default = match &spec.default {
            Some(d) => Some(d.clone()),
            None => match self.data.types.get(&spec.base.oid) {
                Some(TypeObj { def: TypeDef::Domain { default, .. }, .. }) => default.clone(),
                _ => None,
            },
        };

        let oid = self.new_oid()?;
        let array_oid = self.new_oid()?;
        let arr = naming::choose_array_type_name(env.snapshot(), ns, &spec.name, &[])?;
        let obj = TypeObj {
            oid,
            name: spec.name.clone(),
            namespace: ns,
            owner: spec.owner,
            array_type: array_oid,
            array_type_name: non_canonical_array_name(&spec.name, arr),
            def: TypeDef::Domain {
                base: spec.base,
                not_null: spec.not_null.is_some(),
                default,
                collation,
                ndims: spec.ndims,
            },
            acl: None,
        };
        self.put(CatalogObject::Type(obj))?;
        self.record_created(ObjectAddress::type_(oid));

        // Constraints: CHECKs in order, then NOT NULL (names d_check, d_check1, ..., d_not_null).
        let snap = self.snapshot()?;
        let mut used: Vec<String> = Vec::new();
        for c in &spec.checks {
            let name = match &c.name {
                Some(n) => {
                    if used.iter().any(|u| u == n) {
                        return Err(PgError::new(
                            SqlState::DUPLICATE_OBJECT,
                            format!("constraint \"{}\" for domain \"{}\" already exists", n, spec.name),
                        ));
                    }
                    n.clone()
                }
                None => naming::choose_constraint_name(&snap, ns, &spec.name, None, "check", &used)?,
            };
            used.push(name.clone());
            self.put_domain_constraint(oid, ns, name, ConstraintKind::Check, Some(c.expr.clone()), !c.not_valid)?;
        }
        if let Some(nn) = &spec.not_null {
            let name = match nn {
                Some(n) => {
                    if used.iter().any(|u| u == n) {
                        return Err(PgError::new(
                            SqlState::DUPLICATE_OBJECT,
                            format!("constraint \"{}\" for domain \"{}\" already exists", n, spec.name),
                        ));
                    }
                    n.clone()
                }
                None => naming::choose_constraint_name(&snap, ns, &spec.name, None, "not_null", &used)?,
            };
            used.push(name.clone());
            self.put_domain_constraint(oid, ns, name, ConstraintKind::NotNull, None, true)?;
        }
        Ok(oid)
    }

    /// ALTER DOMAIN ... SET DEFAULT expr / DROP DEFAULT (`None`).
    // CONTRACT
    pub fn alter_domain_default(&mut self, domain: Oid, default: Option<StoredExpr>) -> Result<()> {
        self.domain_for_alter(domain)?;
        self.update_type(domain, |t| {
            if let TypeDef::Domain { default: d, .. } = &mut t.def {
                *d = default;
            }
            Ok(())
        })
    }

    /// ALTER DOMAIN ... SET NOT NULL / DROP NOT NULL. Returns, for SET NOT NULL, the (table, attnum)
    /// columns of this domain type that the executor must validate (module docs); empty otherwise.
    // CONTRACT
    pub fn alter_domain_not_null(&mut self, domain: Oid, set: bool, name: Option<&str>) -> Result<Vec<(Oid, i16)>> {
        let t = self.domain_for_alter(domain)?;
        let currently = matches!(t.def, TypeDef::Domain { not_null: true, .. });
        if currently == set {
            return Ok(Vec::new());
        }
        if set {
            let snap = self.snapshot()?;
            let name = match name {
                Some(name) => name.to_string(),
                None => naming::choose_constraint_name(&snap, t.namespace, &t.name, None, "not_null", &[])?,
            };
            self.put_domain_constraint(domain, t.namespace, name, ConstraintKind::NotNull, None, true)?;
            self.update_type(domain, |t| {
                if let TypeDef::Domain { not_null, .. } = &mut t.def {
                    *not_null = true;
                }
                Ok(())
            })?;
            self.domain_columns(domain)
        } else {
            let con = self
                .data
                .constraints
                .values()
                .find(|c| c.domain == domain && c.kind == ConstraintKind::NotNull)
                .map(|c| c.oid);
            let Some(con) = con else {
                return Err(PgError::internal(format!("could not find not-null constraint on domain \"{}\"", t.name)));
            };
            self.remove(ObjKind::Constraint, con)?;
            self.record_dropped(ObjectAddress::constraint(con));
            self.update_type(domain, |t| {
                if let TypeDef::Domain { not_null, .. } = &mut t.def {
                    *not_null = false;
                }
                Ok(())
            })?;
            Ok(Vec::new())
        }
    }

    /// ALTER DOMAIN ... ADD CONSTRAINT. Returns the constraint OID and, unless NOT VALID, the
    /// (table, attnum) columns to validate.
    // CONTRACT
    pub fn add_domain_constraint(&mut self, domain: Oid, spec: &DomainConstraintSpec) -> Result<(Oid, Vec<(Oid, i16)>)> {
        let t = self.domain_for_alter(domain)?;
        let name = match &spec.name {
            Some(n) => {
                if self.domain_constraint_named(domain, n).is_some() {
                    return Err(PgError::new(
                        SqlState::DUPLICATE_OBJECT,
                        format!("constraint \"{}\" for domain \"{}\" already exists", n, t.name),
                    ));
                }
                n.clone()
            }
            None => {
                let snap = self.snapshot()?;
                naming::choose_constraint_name(&snap, t.namespace, &t.name, None, "check", &[])?
            }
        };
        let oid = self.put_domain_constraint(
            domain,
            t.namespace,
            name,
            ConstraintKind::Check,
            Some(spec.expr.clone()),
            !spec.not_valid,
        )?;
        let cols = if spec.not_valid { Vec::new() } else { self.domain_columns(domain)? };
        Ok((oid, cols))
    }

    /// ALTER DOMAIN ... DROP CONSTRAINT. `Ok(false)` when skipped by `missing_ok`.
    // CONTRACT
    pub fn drop_domain_constraint(&mut self, domain: Oid, name: &str, missing_ok: bool, behavior: DropBehavior) -> Result<bool> {
        // Nothing can depend on a domain constraint, so RESTRICT and CASCADE behave alike.
        let _ = behavior;
        self.domain_for_alter(domain)?;
        match self.domain_constraint_named(domain, name) {
            Some(con) => {
                if con.kind == ConstraintKind::NotNull {
                    self.update_type(domain, |t| {
                        if let TypeDef::Domain { not_null, .. } = &mut t.def {
                            *not_null = false;
                        }
                        Ok(())
                    })?;
                }
                self.remove(ObjKind::Constraint, con.oid)?;
                self.record_dropped(ObjectAddress::constraint(con.oid));
                Ok(true)
            }
            None => {
                let dn = self.type_name_for_msg(domain)?;
                if missing_ok {
                    self.notice(PgError::notice(format!(
                        "constraint \"{name}\" of domain \"{dn}\" does not exist, skipping"
                    )));
                    Ok(false)
                } else {
                    Err(PgError::new(
                        SqlState::UNDEFINED_OBJECT,
                        format!("constraint \"{name}\" of domain \"{dn}\" does not exist"),
                    ))
                }
            }
        }
    }

    /// ALTER DOMAIN ... RENAME CONSTRAINT.
    // CONTRACT
    pub fn rename_domain_constraint(&mut self, domain: Oid, old: &str, new: &str) -> Result<()> {
        self.domain_for_alter(domain)?;
        let Some(con) = self.domain_constraint_named(domain, old) else {
            let dn = self.type_name_for_msg(domain)?;
            return Err(PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("constraint \"{old}\" for domain {dn} does not exist"),
            ));
        };
        if self.domain_constraint_named(domain, new).is_some() {
            let dn = self.type_name_for_msg(domain)?;
            return Err(PgError::new(
                SqlState::DUPLICATE_OBJECT,
                format!("constraint \"{new}\" for domain {dn} already exists"),
            ));
        }
        self.update_constraint(con.oid, |c| {
            c.name = new.to_string();
            Ok(())
        })
    }

    /// ALTER DOMAIN ... VALIDATE CONSTRAINT. Returns the columns to validate.
    // CONTRACT
    pub fn validate_domain_constraint(&mut self, domain: Oid, name: &str) -> Result<Vec<(Oid, i16)>> {
        self.domain_for_alter(domain)?;
        let dn = self.type_name_for_msg(domain)?;
        let Some(con) = self.domain_constraint_named(domain, name) else {
            return Err(PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("constraint \"{name}\" of domain \"{dn}\" does not exist"),
            ));
        };
        if con.kind != ConstraintKind::Check {
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("constraint \"{name}\" of domain \"{dn}\" is not a check constraint"),
            ));
        }
        self.update_constraint(con.oid, |c| {
            c.validated = true;
            Ok(())
        })?;
        self.domain_columns(domain)
    }

    // -----------------------------------------------------------------------------------------
    // Composite types
    // -----------------------------------------------------------------------------------------

    /// CREATE TYPE name AS (attrs). Returns the composite's relation OID (= its `typrelid`).
    // CONTRACT
    pub fn create_composite(&mut self, spec: &CreateCompositeSpec) -> Result<Oid> {
        let ns = spec.namespace;
        self.require_schema_create(ns)?;
        self.check_creatable_namespace(ns, &spec.name)?;
        // PG checks the type name first (`type "c" already exists`), then the relation name.
        self.check_type_name_free(ns, &spec.name)?;
        self.check_new_relation_name(ns, &spec.name, false)?;

        let env = self.env()?;
        for a in &spec.attributes {
            self.require_type_usage(a.type_id.oid)?;
        }
        let columns = composite_columns(&env, &spec.attributes)?;

        let oid = self.new_oid()?;
        let rowtype = self.new_oid()?;
        let array_type = self.new_oid()?;
        let arr = naming::choose_array_type_name(env.snapshot(), ns, &spec.name, &[])?;
        let rel = Relation { filenode: 0,
    tablespace: 0,
    detach_pending: false, had_subclass: false, had_index: false, had_trigger: false, system_acls: Vec::new(),
            oid,
            name: spec.name.clone(),
            namespace: ns,
            kind: RelKind::CompositeType,
            owner: spec.owner,
            persistence: Persistence::Permanent,
            on_commit: Default::default(),
            columns,
            rowtype,
            array_type,
            array_type_name: non_canonical_array_name(&spec.name, arr),
            options: Vec::new(),
            acl: None,
            replica_identity: ReplicaIdentity::Nothing,
            row_security: false,
            force_row_security: false,
            toast: None,
            policies: Vec::new(),
            rules: Vec::new(),
            foreign: None,
            view: None,
            partition_key: None,
            partition_of: None,
            of_type: None,
            access_method: 0,
            inherits: Vec::new(),
        };
        self.put(CatalogObject::Relation(rel))?;
        self.record_created(ObjectAddress::relation(oid));
        Ok(oid)
    }

    // -----------------------------------------------------------------------------------------
    // Rename / move / owner
    // -----------------------------------------------------------------------------------------

    /// ALTER TYPE/DOMAIN ... RENAME TO.
    // CONTRACT
    pub fn rename_type(&mut self, ty: Oid, new_name: &str, rewriter: &dyn ExprRewriter) -> Result<()> {
        match self.alterable_type(ty)? {
            Alterable::Composite(rel) => {
                self.require_owner(&ObjectAddress::type_(ty))?;
                let (rowtype, old_name) = match self.data.relations.get(&rel) {
                    Some(r) => (r.rowtype, r.name.clone()),
                    None => return Err(errors::cache_lookup_failed("relation", rel)),
                };
                self.rename_relation(rel, new_name, rewriter)?;
                let schema = self.rowtype_schema_name(rel)?;
                let change = NameChange::Type {
                    oid: rowtype,
                    old_schema: schema.clone(),
                    old: old_name,
                    new_schema: schema,
                    new: new_name.to_string(),
                };
                self.rewrite_dependent_exprs(ObjectAddress::type_(rowtype), &change, rewriter)
            }
            Alterable::Obj(t) => {
                self.require_owner(&ObjectAddress::type_(ty))?;
                let before = self.env()?;
                let ns = t.namespace;
                let old_array_name =
                    t.array_type_name.clone().unwrap_or_else(|| naming::array_type_name(&t.name));
                // Renaming `foo` to `_foo` (its own array's name): the array is moved out of the way
                // by the clash resolution and must keep that name afterwards (PG `RenameTypeInternal`).
                let own_array_clash = old_array_name == new_name;

                self.check_type_name_free(ns, new_name)?;
                self.update_type(ty, |t| {
                    t.name = new_name.to_string();
                    if !own_array_clash {
                        // The array keeps its current name until the new one is chosen below (PG renames
                        // the array only after the type). Otherwise the snapshot would already count
                        // `_<new_name>` as taken by the type's own canonical array name.
                        t.array_type_name = Some(old_array_name.clone());
                    }
                    Ok(())
                })?;
                if !own_array_clash {
                    let snap = self.snapshot()?;
                    let arr = naming::choose_array_type_name(&snap, ns, new_name, &[])?;
                    let stored = non_canonical_array_name(new_name, arr);
                    self.update_type(ty, |t| {
                        t.array_type_name = stored;
                        Ok(())
                    })?;
                }
                let schema = self.schema_name(ns)?;
                let change = NameChange::Type {
                    oid: ty,
                    old_schema: schema.clone(),
                    old: t.name.clone(),
                    new_schema: schema,
                    new: new_name.to_string(),
                };
                self.rewrite_dependent_exprs(ObjectAddress::type_(ty), &change, rewriter)?;
                self.rewrite_statement_texts(&before, &t.name, rewriter)
            }
        }
    }

    /// ALTER TYPE/DOMAIN ... SET SCHEMA.
    // CONTRACT
    pub fn set_type_schema(&mut self, ty: Oid, new_schema: Oid, rewriter: &dyn ExprRewriter) -> Result<()> {
        // PG: LookupCreationNamespace (CREATE privilege on the target) comes first.
        self.require_schema_create(new_schema)?;
        match self.alterable_type(ty)? {
            Alterable::Composite(rel) => {
                self.require_owner(&ObjectAddress::type_(ty))?;
                let (rowtype, name, old_ns) = match self.data.relations.get(&rel) {
                    Some(r) => (r.rowtype, r.name.clone(), r.namespace),
                    None => return Err(errors::cache_lookup_failed("relation", rel)),
                };
                self.set_relation_schema(rel, new_schema, rewriter)?;
                if old_ns != new_schema {
                    let change = NameChange::Type {
                        oid: rowtype,
                        old_schema: self.schema_name(old_ns)?,
                        old: name.clone(),
                        new_schema: self.schema_name(new_schema)?,
                        new: name,
                    };
                    self.rewrite_dependent_exprs(ObjectAddress::type_(rowtype), &change, rewriter)?;
                }
                Ok(())
            }
            Alterable::Obj(t) => {
                self.require_owner(&ObjectAddress::type_(ty))?;
                let before = self.env()?;
                if t.namespace == new_schema {
                    return Ok(());
                }
                self.check_set_namespace(t.namespace, new_schema)?;
                self.check_creatable_namespace(new_schema, &t.name)?;
                let snap = self.snapshot()?;
                let ns_name = snap
                    .namespace(new_schema)
                    .map(|n| n.name.clone())
                    .ok_or_else(|| errors::cache_lookup_failed("schema", new_schema))?;
                if snap.user_type_in_namespace(new_schema, &t.name).is_some() {
                    return Err(PgError::new(
                        SqlState::DUPLICATE_OBJECT,
                        format!("type \"{}\" already exists in schema \"{}\"", t.name, ns_name),
                    ));
                }
                let arr_name = t.array_type_name.clone().unwrap_or_else(|| naming::array_type_name(&t.name));
                if snap.user_type_in_namespace(new_schema, &arr_name).is_some() {
                    return Err(PgError::new(
                        SqlState::DUPLICATE_OBJECT,
                        format!("type \"{}\" already exists in schema \"{}\"", arr_name, ns_name),
                    ));
                }
                self.update_type(ty, |t| {
                    t.namespace = new_schema;
                    Ok(())
                })?;
                // Domain constraints live in the domain's schema (PG `AlterConstraintNamespaces`).
                let cons: Vec<Oid> = self.data.constraints.values().filter(|c| c.domain == ty).map(|c| c.oid).collect();
                for c in cons {
                    self.update_constraint(c, |c| {
                        c.namespace = new_schema;
                        Ok(())
                    })?;
                }
                let change = NameChange::Type {
                    oid: ty,
                    old_schema: self.schema_name(t.namespace)?,
                    old: t.name.clone(),
                    new_schema: ns_name,
                    new: t.name.clone(),
                };
                self.rewrite_dependent_exprs(ObjectAddress::type_(ty), &change, rewriter)?;
                self.rewrite_statement_texts(&before, &t.name, rewriter)
            }
        }
    }

    /// ALTER TYPE/DOMAIN ... OWNER TO.
    // CONTRACT
    pub fn alter_type_owner(&mut self, ty: Oid, new_owner: Oid) -> Result<()> {
        self.change_type_owner(ty, new_owner, true)
    }

    /// OWNER TO with the schema CREATE check made explicit (`schema_create`, see
    /// [`CatalogTxn::change_relation_owner`]): REASSIGN OWNED passes false.
    pub(crate) fn change_type_owner(&mut self, ty: Oid, new_owner: Oid, schema_create: bool) -> Result<()> {
        match self.alterable_type(ty)? {
            Alterable::Composite(rel) => {
                if self.data.relations.get(&rel).is_some_and(|r| r.owner != new_owner) {
                    self.require_owner(&ObjectAddress::type_(ty))?;
                }
                self.change_relation_owner(rel, new_owner, schema_create)
            }
            Alterable::Obj(t) => {
                // Same owner: success (dump restoration), before any permission check.
                if t.owner == new_owner {
                    return Ok(());
                }
                let snap = self.snapshot()?;
                let new_owner_name = match snap.role_name(new_owner) {
                    Some(n) => n.to_string(),
                    None => return Err(errors::cache_lookup_failed("role", new_owner)),
                };
                let me = self.current_user();
                if !self.is_superuser(me)? {
                    self.require_owner(&ObjectAddress::type_(ty))?;
                    let graph = crate::acl::RoleGraph::build(&snap, self.env.database())?;
                    if !graph.can_set_role(me, new_owner)? {
                        return Err(PgError::new(
                            SqlState::INSUFFICIENT_PRIVILEGE,
                            format!("must be able to SET ROLE \"{new_owner_name}\""),
                        ));
                    }
                    let ns = snap
                        .namespace(t.namespace)
                        .cloned()
                        .ok_or_else(|| errors::cache_lookup_failed("schema", t.namespace))?;
                    let acl = crate::acl::effective_acl(crate::acl::AclObject::Schema, ns.owner, ns.acl.as_ref())?;
                    let mask = crate::acl::privilege_mask(&graph, new_owner, ns.owner, &acl, acl_mode::CREATE, false)?;
                    if schema_create && mask & acl_mode::CREATE == 0 {
                        return Err(errors::permission_denied_for("schema", &ns.name));
                    }
                }
                let old_owner = t.owner;
                // The multirange type follows its range type (PG `AlterTypeOwnerInternal`).
                if let TypeDef::Range(range) = &t.def {
                    self.change_type_owner(range.multirange, new_owner, schema_create)?;
                }
                self.update_type(ty, |t| {
                    t.owner = new_owner;
                    let new_acl = match t.acl.as_ref() {
                        Some(a) => Some(crate::acl::aclnewowner(a, old_owner, new_owner)?),
                        None => None,
                    };
                    t.acl = new_acl;
                    Ok(())
                })
            }
        }
    }

    /// (table, attnum) of every non-dropped column whose declared type is the domain `domain`
    /// (or an array of it) - used for validation lists.
    // CONTRACT
    pub fn domain_columns(&mut self, domain: Oid) -> Result<Vec<(Oid, i16)>> {
        // The domain and every domain layered on top of it: their values are what is checked.
        let mut tys: BTreeSet<Oid> = BTreeSet::from([domain]);
        loop {
            let before = tys.len();
            for t in self.data.types.values() {
                if matches!(&t.def, TypeDef::Domain { base, .. } if tys.contains(&base.oid)) {
                    tys.insert(t.oid);
                }
            }
            if tys.len() == before {
                break;
            }
        }
        // Arrays, composite types (the row types of tables and views too) and ranges that hold a value of
        // the domain, however deeply: PG cannot check values there (`find_composite_type_dependencies`).
        // Each is kept with the domain it holds, which the error names.
        let snap = self.snapshot()?;
        let arrays = tys.iter().filter_map(|oid| self.data.types.get(oid).map(|t| (t.array_type, *oid)));
        let mut wrapped: BTreeMap<Oid, Oid> = arrays.filter(|(array, _)| *array != 0).collect();
        loop {
            let before = wrapped.len();
            let held = |wrapped: &BTreeMap<Oid, Oid>, oid: Oid| tys.get(&oid).or_else(|| wrapped.get(&oid)).copied();
            for ty in self.data.types.values() {
                let found = match &ty.def {
                    TypeDef::Domain { base, .. } => wrapped.get(&base.oid).copied(),
                    TypeDef::Range(range) => held(&wrapped, range.subtype),
                    TypeDef::Multirange { range, .. } => wrapped.get(range).copied(),
                    _ => None,
                };
                if let Some(of) = found {
                    wrapped.entry(ty.oid).or_insert(of);
                    if ty.array_type != 0 {
                        wrapped.entry(ty.array_type).or_insert(of);
                    }
                }
            }
            for r in snap.user_relations().filter(|r| r.rowtype != 0) {
                if let Some(of) = r.visible_columns().find_map(|c| held(&wrapped, c.type_id.oid)) {
                    wrapped.entry(r.rowtype).or_insert(of);
                    if r.array_type != 0 {
                        wrapped.entry(r.array_type).or_insert(of);
                    }
                }
            }
            if wrapped.len() == before {
                break;
            }
        }
        let mut out = Vec::new();
        for r in self.data.relations.values() {
            if !matches!(r.kind, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable) {
                continue;
            }
            for c in &r.columns {
                if let Some(of) = wrapped.get(&c.type_id.oid).filter(|_| !c.dropped) {
                    let name = self.data.types.get(of).map(|t| t.name.as_str()).unwrap_or_default();
                    let msg = format!("cannot alter type \"{name}\" because column \"{}.{}\" uses it", r.name, c.name);
                    return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, msg));
                }
                if !c.dropped && tys.contains(&c.type_id.oid) {
                    out.push((r.oid, c.attnum));
                }
            }
        }
        Ok(out)
    }
}

/// The forms of ALTER DOMAIN that check stored values.
pub enum DomainCheck<'a> {
    SetNotNull,
    /// ADD CONSTRAINT ... CHECK that is not NOT VALID, with the name if one is written.
    Add(Option<&'a str>),
    Validate(&'a str),
}

/// The relations PG `get_rels_with_domain` locks for `check`, in its order (what depends on a domain in the
/// order it was made, a domain on top of it in its place). `true` marks a relation without stored rows, whose
/// lock is given back at once. Nothing when the statement fails, or does nothing, before it reads any value.
pub fn domain_check_locks(env: &CatalogEnv, domain: Oid, check: DomainCheck<'_>) -> Vec<(Oid, bool)> {
    let data = env.snapshot().data();
    let Some(TypeDef::Domain { not_null, .. }) = data.types.get(&domain).map(|t| &t.def) else { return Vec::new() };
    if ownership::require(env, &ObjectAddress::type_(domain), None).is_err() {
        return Vec::new();
    }
    let named = |name: &str| data.constraints.values().find(|c| c.domain == domain && c.name == name);
    let reads = match check {
        DomainCheck::SetNotNull => !*not_null,
        DomainCheck::Add(name) => name.is_none_or(|name| named(name).is_none()),
        DomainCheck::Validate(name) => named(name).is_some_and(|c| c.kind == ConstraintKind::Check),
    };
    let mut out = Vec::new();
    if reads {
        add_domain_users(env.snapshot(), domain, &mut out);
    }
    out
}

fn add_domain_users(snap: &CatalogSnapshot, domain: Oid, out: &mut Vec<(Oid, bool)>) {
    let data = snap.data();
    let domains = data.types.values().filter(|t| matches!(&t.def, TypeDef::Domain { base, .. } if base.oid == domain));
    let mut users: Vec<(Oid, Option<bool>)> = domains.map(|t| (t.oid, None)).collect();
    for r in snap.user_relations() {
        let holds_rows = match r.kind {
            RelKind::Table | RelKind::MatView => true,
            RelKind::PartitionedTable | RelKind::View | RelKind::ForeignTable => false,
            _ => continue,
        };
        if r.visible_columns().any(|c| c.type_id.oid == domain) {
            users.push((r.oid, Some(!holds_rows)));
        }
    }
    users.sort_unstable_by_key(|(oid, _)| *oid);
    for (oid, momentary) in users {
        match momentary {
            Some(momentary) => out.push((oid, momentary)),
            None => add_domain_users(snap, oid, out),
        }
    }
}
