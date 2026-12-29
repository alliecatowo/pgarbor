//! ALTER FUNCTION / PROCEDURE operations and dependent expression rewriting extracted from `function`.
use super::*;

impl<'a> CatalogTxn<'a> {
    /// ALTER FUNCTION/PROCEDURE ... attribute changes.
    // CONTRACT
    pub fn alter_function_attrs(&mut self, func: Oid, changes: &FunctionChanges) -> Result<()> {
        let old = self.function_or_err(func)?;
        self.require_owner(&ObjectAddress::proc(func)).map_err(|e| match old.kind {
            FuncKind::Procedure if e.sqlstate == SqlState::INSUFFICIENT_PRIVILEGE => errors::must_be_owner("procedure", &old.name),
            _ => e,
        })?;
        let mut f = old;
        if let Some(c) = changes.cost {
            if c.is_nan() || c <= 0.0 {
                return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "COST must be positive"));
            }
            f.cost = c;
        }
        if let Some(r) = changes.rows {
            if r.is_nan() || r <= 0.0 {
                return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "ROWS must be positive"));
            }
            if !f.retset {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    "ROWS is not applicable when function does not return a set",
                ));
            }
            f.rows = r;
        }
        if let Some(support) = changes.support {
            f.support = support;
        }
        if let Some(v) = changes.volatility {
            f.volatility = v;
        }
        if let Some(s) = changes.strict {
            f.strict = s;
        }
        if let Some(s) = changes.security_definer {
            f.security_definer = s;
        }
        if let Some(l) = changes.leakproof {
            f.leakproof = l;
        }
        if let Some(p) = changes.parallel {
            f.parallel = match p {
                b's' | b'r' | b'u' => p,
                other => return Err(PgError::internal(format!("invalid parallel safety value {other}"))),
            };
        }
        if changes.reset_all {
            f.config.clear();
        } else {
            for name in &changes.reset_config {
                f.config.retain(|c| !config_name(c).eq_ignore_ascii_case(name));
            }
        }
        for entry in &changes.set_config {
            let key = config_name(entry);
            match f.config.iter_mut().find(|c| config_name(c).eq_ignore_ascii_case(key)) {
                Some(slot) => *slot = entry.clone(),
                None => f.config.push(entry.clone()),
            }
        }
        self.put(CatalogObject::Function(f))
    }

    /// ALTER FUNCTION ... [NO] DEPENDS ON EXTENSION (PG `ExecAlterObjectDependsStmt`). Repeating either form
    /// changes nothing.
    pub fn function_depends_on_extension(&mut self, func: Oid, extension: Oid, remove: bool) -> Result<()> {
        let mut f = self.function_or_err(func)?;
        self.require_owner(&ObjectAddress::proc(func))?;
        f.extensions.retain(|e| *e != extension);
        if !remove {
            f.extensions.push(extension);
        }
        self.put(CatalogObject::Function(f))
    }

    /// ALTER FUNCTION ... RENAME TO.
    // CONTRACT
    pub fn rename_function(&mut self, func: Oid, new_name: &str, rewriter: &dyn ExprRewriter) -> Result<()> {
        let old = self.function_or_err(func)?;
        self.require_owner(&ObjectAddress::proc(func))?;
        self.require_schema_create(old.namespace)?;
        let in_types = old.in_arg_types();
        let snap = self.snapshot()?;
        let clash = snap
            .functions_in_namespace(old.namespace, new_name)
            .into_iter()
            .any(|g| g.in_arg_types() == in_types);
        if clash {
            let env = self.env()?;
            return Err(schema_clash_error(&env, &snap, old.namespace, new_name, &in_types)?);
        }
        let before = self.env()?;
        let schema = snap
            .namespace(old.namespace)
            .map(|n| n.name.clone())
            .ok_or_else(|| errors::cache_lookup_failed("schema", old.namespace))?;
        let mut renamed = old.clone();
        renamed.name = new_name.to_string();
        self.put(CatalogObject::Function(renamed))?;
        self.rewrite_function_dependents(
            ObjectAddress::proc(func),
            &NameChange::Function {
                oid: func,
                old_schema: schema.clone(),
                old: old.name.clone(),
                new_schema: schema,
                new: new_name.to_string(),
            },
            rewriter,
        )?;
        self.rewrite_statement_texts(&before, &old.name, rewriter)
    }

    /// ALTER FUNCTION ... SET SCHEMA.
    // CONTRACT
    pub fn set_function_schema(&mut self, func: Oid, new_schema: Oid, rewriter: &dyn ExprRewriter) -> Result<()> {
        let old = self.function_or_err(func)?;
        // PG `LookupCreationNamespace`: CREATE on the new schema comes first, also when it is the old one.
        self.require_schema_create(new_schema)?;
        if old.namespace == new_schema {
            return Ok(());
        }
        self.require_owner(&ObjectAddress::proc(func))?;
        let before = self.env()?;
        self.check_set_namespace(old.namespace, new_schema)?;
        self.check_creatable_namespace(new_schema, &old.name)?;
        let in_types = old.in_arg_types();
        let snap = self.snapshot()?;
        let clash = snap
            .functions_in_namespace(new_schema, &old.name)
            .into_iter()
            .any(|g| g.in_arg_types() == in_types);
        if clash {
            let env = self.env()?;
            return Err(schema_clash_error(&env, &snap, new_schema, &old.name, &in_types)?);
        }
        let old_schema_name = snap
            .namespace(old.namespace)
            .map(|n| n.name.clone())
            .ok_or_else(|| errors::cache_lookup_failed("schema", old.namespace))?;
        let new_schema_name = snap
            .namespace(new_schema)
            .map(|n| n.name.clone())
            .ok_or_else(|| errors::cache_lookup_failed("schema", new_schema))?;
        let mut moved = old.clone();
        moved.namespace = new_schema;
        self.put(CatalogObject::Function(moved))?;
        self.rewrite_function_dependents(
            ObjectAddress::proc(func),
            &NameChange::Function {
                oid: func,
                old_schema: old_schema_name,
                old: old.name.clone(),
                new_schema: new_schema_name,
                new: old.name.clone(),
            },
            rewriter,
        )?;
        self.rewrite_statement_texts(&before, &old.name, rewriter)
    }

    /// ALTER FUNCTION ... OWNER TO.
    // CONTRACT
    pub fn alter_function_owner(&mut self, func: Oid, new_owner: Oid) -> Result<()> {
        let old = self.function_or_err(func)?;
        // Nothing changes, so nothing is checked.
        if old.owner == new_owner {
            return Ok(());
        }
        self.require_owner(&ObjectAddress::proc(func))?;
        let snap = self.snapshot()?;
        let new_owner_name = snap
            .role(new_owner)
            .map(|r| r.name.clone())
            .ok_or_else(|| errors::cache_lookup_failed("role", new_owner))?;
        let cur = self.current_user();
        if !self.is_superuser(cur)? {
            let env = self.env()?;
            let graph = RoleGraph::build(&snap, env.database())?;
            // PG 16+ `AlterFunctionOwner_internal` uses `check_can_set_role`, not membership.
            if !graph.can_set_role(cur, new_owner)? {
                return Err(PgError::new(
                    SqlState::INSUFFICIENT_PRIVILEGE,
                    format!("must be able to SET ROLE \"{new_owner_name}\""),
                ));
            }
            self.require_schema_create_for(new_owner, old.namespace)?;
        }
        let mut owned = old.clone();
        owned.owner = new_owner;
        owned.acl = match &old.acl {
            Some(a) => Some(crate::acl::aclnewowner(a, old.owner, new_owner)?),
            None => None,
        };
        self.put(CatalogObject::Function(owned))
    }

    /// The persisted function `func`, or XX000 `cache lookup failed`.
    fn function_or_err(&self, func: Oid) -> Result<Function> {
        self.data().functions.get(&func).cloned().ok_or_else(|| errors::cache_lookup_failed("function", func))
    }

    /// `name(argtype,...)` of a persisted routine (for hints): PG `format_procedure`.
    pub(super) fn routine_signature(&mut self, f: &Function) -> Result<String> {
        let env = self.env()?;
        format_signature(&env, f.namespace, &f.name, &f.in_arg_types(), false)
    }

    /// Rewrites every stored expression that depends on `target` (a function) through `rewriter`:
    /// relation column defaults and generation expressions, view queries, partition key
    /// expressions, index keys and predicates, CHECK constraints, domain defaults, and function
    /// argument defaults and BEGIN ATOMIC bodies. Runs after the renamed object is written, so the
    /// rewriter sees the catalog after the change.
    fn rewrite_function_dependents(
        &mut self,
        target: ObjectAddress,
        change: &NameChange,
        rewriter: &dyn ExprRewriter,
    ) -> Result<()> {
        let env = self.env()?;
        let mut updates: Vec<CatalogObject> = Vec::new();
        let data = self.data();
        for rel in data.relations.values() {
            let mut r = rel.clone();
            let mut hit = false;
            for col in r.columns.iter_mut() {
                if let Some(d) = col.default.as_mut() {
                    hit |= rewrite_if_depends(&mut d.expr, target, change, rewriter, &env)?;
                }
            }
            if let Some(v) = r.view.as_mut() {
                hit |= rewrite_if_depends(&mut v.query, target, change, rewriter, &env)?;
            }
            if let Some(pk) = r.partition_key.as_mut() {
                for e in pk.exprs.iter_mut() {
                    hit |= rewrite_if_depends(e, target, change, rewriter, &env)?;
                }
            }
            for p in r.policies.iter_mut() {
                for e in [&mut p.using, &mut p.with_check].into_iter().flatten() {
                    hit |= rewrite_if_depends(e, target, change, rewriter, &env)?;
                }
            }
            if hit {
                updates.push(CatalogObject::Relation(r));
            }
        }
        for idx in data.indexes.values() {
            let mut x = idx.clone();
            let mut hit = false;
            for key in x.keys.iter_mut() {
                if let Some(e) = key.expr.as_mut() {
                    hit |= rewrite_if_depends(e, target, change, rewriter, &env)?;
                }
            }
            if let Some(p) = x.predicate.as_mut() {
                hit |= rewrite_if_depends(p, target, change, rewriter, &env)?;
            }
            if hit {
                updates.push(CatalogObject::Index(x));
            }
        }
        for c in data.constraints.values() {
            let mut x = c.clone();
            let changed = match x.check.as_mut() {
                Some(e) => rewrite_if_depends(e, target, change, rewriter, &env)?,
                None => false,
            };
            if changed {
                updates.push(CatalogObject::Constraint(x));
            }
        }
        for t in data.types.values() {
            let mut x = t.clone();
            let changed = match &mut x.def {
                TypeDef::Domain { default: Some(e), .. } => rewrite_if_depends(e, target, change, rewriter, &env)?,
                _ => false,
            };
            if changed {
                updates.push(CatalogObject::Type(x));
            }
        }
        for g in data.functions.values() {
            let mut x = g.clone();
            let mut hit = false;
            for a in x.args.iter_mut() {
                if let Some(e) = a.default.as_mut() {
                    hit |= rewrite_if_depends(e, target, change, rewriter, &env)?;
                }
            }
            if hit {
                updates.push(CatalogObject::Function(x));
            }
        }
        for obj in updates {
            self.put(obj)?;
        }
        self.rewrite_trigger_conditions(&|e| e.depends_on.contains(&target), change, rewriter, &env)
    }
}
