//! Type rename/schema/owner changes and dependent-relation locking extracted from `typedef_domain`.
use super::*;
use crate::ownership;
use crate::snapshot::CatalogSnapshot;
use std::collections::{BTreeMap, BTreeSet};

impl<'a> CatalogTxn<'a> {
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
