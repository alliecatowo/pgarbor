//! Domain and composite type creation/alteration extracted from `typedef`.
use super::*;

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
}
