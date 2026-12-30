//! `ALTER OPERATOR` and `DROP OPERATOR` methods extracted from `ext_operator`.
use super::*;

impl<'a> CatalogTxn<'a> {
    /// ALTER OPERATOR ... SET (...) (`AlterOperator`).
    pub fn alter_operator_set(&mut self, op_ref: &OperRef, defs: &[DefItem]) -> Result<()> {
        let env = self.env()?;
        let oid = lookup_oper_with_args(&env, op_ref, false)?.unwrap_or(0);
        let info = env.operator_info(oid).ok_or_else(|| errors::cache_lookup_failed("operator", oid))?;
        let mut restrict: Option<Option<QName>> = None;
        let mut join: Option<Option<QName>> = None;
        let mut commutator: Option<QName> = None;
        let mut negator: Option<QName> = None;
        let mut merges: Option<bool> = None;
        let mut hashes: Option<bool> = None;
        for d in defs {
            let param = if d.value.is_none() { None } else { Some(def_qname(d)?) };
            match d.name.as_str() {
                "restrict" => restrict = Some(param),
                "join" => join = Some(param),
                "commutator" => commutator = Some(def_qname(d)?),
                "negator" => negator = Some(def_qname(d)?),
                "merges" => merges = Some(def_bool(d)?),
                "hashes" => hashes = Some(def_bool(d)?),
                "leftarg" | "rightarg" | "function" | "procedure" => {
                    return Err(PgError::new(
                        SqlState::SYNTAX_ERROR,
                        format!("operator attribute \"{}\" cannot be changed", d.name),
                    ))
                }
                other => {
                    return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("operator attribute \"{other}\" not recognized")))
                }
            }
        }
        self.require_operator_owner(oid, &info.name)?;
        let restrict_oid = match &restrict {
            Some(Some(r)) => self.restriction_estimator(r)?,
            _ => 0,
        };
        let join_oid = match &join {
            Some(Some(j)) => self.join_estimator(j)?,
            _ => 0,
        };
        let commutator_oid = match &commutator {
            Some(c) => self.validate_operator_reference(c, info.right, info.left)?,
            None => 0,
        };
        let negator_oid = match &negator {
            Some(n) => {
                let o = self.validate_operator_reference(n, info.left, info.right)?;
                if o == info.oid {
                    return Err(PgError::new(INVALID_FUNCTION_DEFINITION, "operator cannot be its own negator"));
                }
                o
            }
            None => 0,
        };
        let already = |attr: &str| {
            Err(PgError::new(
                INVALID_FUNCTION_DEFINITION,
                format!("operator attribute \"{attr}\" cannot be changed if it has already been set"),
            ))
        };
        if commutator_oid != 0 && info.commutator != 0 && commutator_oid != info.commutator {
            return already("commutator");
        }
        if negator_oid != 0 && info.negator != 0 && negator_oid != info.negator {
            return already("negator");
        }
        if merges == Some(false) && info.can_merge {
            return already("merges");
        }
        if hashes == Some(false) && info.can_hash {
            return already("hashes");
        }
        validate_params(
            info.left,
            info.right,
            info.result,
            OperatorFlags {
                commutator: commutator_oid != 0,
                negator: negator_oid != 0,
                restrict: restrict_oid != 0,
                join: join_oid != 0,
                merges: merges.unwrap_or(false),
                hashes: hashes.unwrap_or(false),
            },
        )?;
        let Some(mut op) = self.snapshot()?.user_operator(oid).cloned() else {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("permission denied: \"{}\" is a system catalog", info.name),
            ));
        };
        if restrict.is_some() {
            op.restrict = restrict_oid;
        }
        if join.is_some() {
            op.join = join_oid;
        }
        if commutator_oid != 0 {
            op.commutator = commutator_oid;
        }
        if negator_oid != 0 {
            op.negator = negator_oid;
        }
        if let Some(m) = merges {
            op.can_merge = m;
        }
        if let Some(h) = hashes {
            op.can_hash = h;
        }
        self.put_ext(ExtObject::Operator(op))?;
        if commutator_oid != 0 || negator_oid != 0 {
            self.operator_upd(oid, commutator_oid, negator_oid)?;
        }
        Ok(())
    }

    /// `ValidateOperatorReference`.
    fn validate_operator_reference(&mut self, name: &QName, left: Oid, right: Oid) -> Result<Oid> {
        let env = self.env()?;
        let found = env.lookup_operator(name.schema.as_deref(), &name.name, left, right)?;
        let Some(oid) = found else {
            return Err(PgError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!("operator does not exist: {}", op_signature(&env, name, left, right)),
            ));
        };
        if env.operator_info(oid).is_some_and(|o| o.proc == 0) {
            return Err(PgError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!("operator is only a shell: {}", op_signature(&env, name, left, right)),
            ));
        }
        let shown = name.display();
        self.require_operator_owner(oid, &shown)?;
        Ok(oid)
    }

    /// ALTER OPERATOR ... OWNER TO.
    pub fn alter_operator_owner(&mut self, op_ref: &OperRef, owner: Oid) -> Result<()> {
        let env = self.env()?;
        let oid = lookup_oper_with_args(&env, op_ref, false)?.unwrap_or(0);
        self.alter_ext_owner(&ObjectAddress::new(ObjClass::Operator, oid), owner)
    }

    /// ALTER OPERATOR ... SET SCHEMA.
    pub fn alter_operator_schema(&mut self, op_ref: &OperRef, schema: &str) -> Result<()> {
        let env = self.env()?;
        let oid = lookup_oper_with_args(&env, op_ref, false)?.unwrap_or(0);
        let ns = env.explicit_namespace_oid(schema)?;
        self.set_ext_schema(&ObjectAddress::new(ObjClass::Operator, oid), ns)
    }

    /// DROP OPERATOR (`RemoveObjects`): missing operators error, or with IF EXISTS give the NOTICE
    /// `operator ### does not exist, skipping` (`schema "s" does not exist, skipping`).
    pub fn drop_operators(&mut self, if_exists: bool, ops: &[OperRef], cascade: bool) -> Result<()> {
        let env = self.env()?;
        let mut targets = Vec::new();
        for op in ops {
            let found = match lookup_oper_with_args(&env, op, if_exists) {
                Err(e) if if_exists && matches!(e.sqlstate, SqlState::UNDEFINED_OBJECT | SqlState::INVALID_SCHEMA_NAME) => {
                    self.notice(PgError::notice(format!("{}, skipping", e.message)));
                    continue;
                }
                found => found?,
            };
            match found {
                Some(oid) => {
                    let _info = env.operator_info(oid).ok_or_else(|| errors::cache_lookup_failed("operator", oid))?;
                    let addr = ObjectAddress::new(ObjClass::Operator, oid);
                    if !addr.is_pinned() {
                        self.require_drop(&addr, Written::as_named(&op.name.display()))?;
                    }
                    if !targets.contains(&addr) {
                        targets.push(addr);
                    }
                }
                None => {
                    if let Some(s) = &op.name.schema
                        && env.explicit_namespace(s).is_none() {
                            self.notice(PgError::notice(format!("schema \"{s}\" does not exist, skipping")));
                            continue;
                        }
                    self.notice(PgError::notice(format!("operator {} does not exist, skipping", op.name.display())));
                }
            }
        }
        if targets.is_empty() {
            return Ok(());
        }
        let behavior = if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict };
        self.drop_objects(&targets, behavior)
    }
}
