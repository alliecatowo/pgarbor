//! `CatalogEnv` lookups for extensibility objects, extracted from `ext`.
use super::*;
use crate::CatalogSnapshot;
use crate::stored_names::{ambiguous, NameUse};
use pgarbor_types::catalog_data::{CastContext, CastMethod};
use pgarbor_types::names::display_name;
use pgarbor_types::resolve::oper::OperCandidate;
use pgarbor_types::text::format::quote_identifier;

// ------------------------------------------------------------------ env lookups

impl CatalogEnv {
    /// `(namespace, path_pos)` pairs searched for a possibly-qualified name; qualified with a
    /// missing schema → 3F000.
    fn searched_namespaces(&self, schema: Option<&str>) -> Result<Vec<(Oid, u32)>> {
        Ok(match schema {
            Some(s) => {
                vec![(self.namespace_for_use(s)?, 0)]
            }
            None => self.path().routine_path().enumerate().map(|(i, ns)| (ns, i as u32)).collect(),
        })
    }

    /// Apply any persisted commutator/negator back-links onto a built-in operator.
    fn builtin_oper_info(snap: &CatalogSnapshot, o: &catalog_data::BuiltinOperator) -> OperInfo {
        let mut info = OperInfo::from_builtin(o);
        if let Some(link) = snap.builtin_operator_link(o.oid) {
            if link.commutator != 0 {
                info.commutator = link.commutator;
            }
            if link.negator != 0 {
                info.negator = link.negator;
            }
        }
        info
    }

    /// Operator by OID (builtin or user).
    pub fn operator_info(&self, oid: Oid) -> Option<OperInfo> {
        if let Some(o) = catalog_data::builtin_operator(oid) {
            return Some(Self::builtin_oper_info(self.snapshot(), o));
        }
        self.snapshot().user_operator(oid).map(OperInfo::from_user)
    }

    /// Every operator (builtin and user) named `name` in namespace `ns`.
    fn operators_in_ns(&self, ns: Oid, name: &str) -> Vec<OperInfo> {
        let mut out = Vec::new();
        if ns == builtin::PG_CATALOG_NAMESPACE {
            let snap = self.snapshot();
            out.extend(catalog_data::operators_named(name).map(|o| Self::builtin_oper_info(snap, o)));
        }
        out.extend(self.snapshot().user_operators().filter(|o| o.namespace == ns && o.name == name).map(OperInfo::from_user));
        out
    }

    /// Operators an unqualified `name` can mean among the dependencies of the stored text being
    /// re-bound. Two with the same operand types cannot be told apart.
    fn stored_operators(&self, name: &str) -> Result<Vec<OperInfo>> {
        let deps = self.stored_deps(crate::model::ObjClass::Operator).unwrap_or_default();
        let found = deps
            .into_iter()
            .filter_map(|oid| self.snapshot().user_operator(oid))
            .filter(|o| o.name == name)
            .map(|o| (o.oid, o.namespace))
            .collect();
        let mut out: Vec<OperInfo> = Vec::new();
        for oid in self.unqualified_candidates(name, found, NameUse::Operator) {
            let Some(o) = self.snapshot().user_operator(oid).map(OperInfo::from_user) else { continue };
            if out.iter().any(|p| p.kind == o.kind && p.left == o.left && p.right == o.right) {
                return Err(ambiguous(name));
            }
            out.push(o);
        }
        Ok(out)
    }

    /// Operator resolution candidates for `[schema.]name` (PG `OpernameGetCandidates`): every
    /// operator with that name in the searched namespaces, `path_pos` = namespace position; an
    /// operator hidden by an identical signature earlier in the path is dropped by
    /// `resolve_operator`. Shell operators are included (resolution reports them).
    pub fn operator_candidates(&self, schema: Option<&str>, name: &str) -> Result<Vec<OperCandidate>> {
        let searched = self.searched_namespaces(schema)?;
        let mut out = Vec::new();
        for (ns, pos) in searched {
            for o in self.operators_in_ns(ns, name) {
                out.push(OperCandidate {
                    oid: o.oid,
                    name: o.name.clone(),
                    kind: if o.kind == b'l' { OprKind::Prefix } else { OprKind::Infix },
                    left: o.left,
                    right: o.right,
                    result: o.result,
                    proc: o.proc,
                    commutator: o.commutator,
                    negator: o.negator,
                    path_pos: pos,
                });
            }
        }
        if schema.is_none() {
            let recorded = self.stored_operators(name)?;
            // A recorded operator wins over a builtin of the same signature.
            if !recorded.is_empty() {
                for c in &mut out {
                    c.path_pos = 1;
                }
            }
            for o in recorded {
                out.push(OperCandidate {
                    oid: o.oid,
                    name: o.name.clone(),
                    kind: if o.kind == b'l' { OprKind::Prefix } else { OprKind::Infix },
                    left: o.left,
                    right: o.right,
                    result: o.result,
                    proc: o.proc,
                    commutator: o.commutator,
                    negator: o.negator,
                    path_pos: 0,
                });
            }
        }
        Ok(out)
    }

    /// Exact operator lookup (PG `OpernameGetOprid`): `left = 0` for prefix operators.
    pub fn lookup_operator(&self, schema: Option<&str>, name: &str, left: Oid, right: Oid) -> Result<Option<Oid>> {
        if schema.is_none()
            && let Some(o) = self.stored_operators(name)?.into_iter().find(|o| o.left == left && o.right == right) {
                return Ok(Some(o.oid));
            }
        for (ns, _) in self.searched_namespaces(schema)? {
            if let Some(oid) = self.operator_in_namespace(ns, name, left, right) {
                return Ok(Some(oid));
            }
        }
        Ok(None)
    }

    /// The operator with exactly this name and signature in the namespace with OID `ns` (PG `OperatorGet`).
    pub fn operator_in_namespace(&self, ns: Oid, name: &str, left: Oid, right: Oid) -> Option<Oid> {
        self.operators_in_ns(ns, name).into_iter().find(|o| o.left == left && o.right == right).map(|o| o.oid)
    }

    /// PG `OperatorIsVisible`.
    pub fn operator_is_visible(&self, oid: Oid) -> bool {
        let Some(info) = self.operator_info(oid) else { return false };
        if !self.path().effective.contains(&info.namespace) {
            return false;
        }
        match self.lookup_operator(None, &info.name, info.left, info.right) {
            Ok(Some(found)) => found == oid,
            _ => false,
        }
    }

    /// `regoperatorout` text: `name(left,right)` (`NONE` for a missing side), schema-qualified when
    /// the operator is not visible.
    pub fn format_operator(&self, oid: Oid) -> Option<String> {
        let info = self.operator_info(oid)?;
        let mut out = String::new();
        if !self.operator_is_visible(oid) {
            let ns = self.snapshot().namespace(info.namespace).map(|n| n.name.clone()).unwrap_or_default();
            out.push_str(&quote_identifier(&ns).unwrap_or(ns));
            out.push('.');
        }
        out.push_str(&info.name);
        out.push('(');
        if info.left == 0 {
            out.push_str("NONE");
        } else {
            out.push_str(&display_name(self, info.left));
        }
        out.push(',');
        if info.right == 0 {
            out.push_str("NONE");
        } else {
            out.push_str(&display_name(self, info.right));
        }
        out.push(')');
        Some(out)
    }

    /// `regoperout` text: the bare name when it is the only visible operator of that name, else
    /// schema-qualified.
    pub fn format_oper_name(&self, oid: Oid) -> Option<String> {
        let info = self.operator_info(oid)?;
        let cands = self.operator_candidates(None, &info.name).unwrap_or_default();
        if cands.len() == 1 && cands[0].oid == oid {
            return Some(info.name);
        }
        let ns = self.snapshot().namespace(info.namespace).map(|n| n.name.clone()).unwrap_or_default();
        Some(format!("{}.{}", quote_identifier(&ns).unwrap_or(ns), info.name))
    }

    // -------------------------------------------------------------- access methods

    /// Access method OID by name.
    pub fn access_method_oid(&self, name: &str) -> Option<Oid> {
        builtin::ACCESS_METHODS
            .iter()
            .find(|a| a.name == name)
            .map(|a| a.oid)
            .or_else(|| self.snapshot().user_access_method_by_name(name).map(|a| a.oid))
    }
    /// Name of the built-in or user-defined access method `oid`.
    pub fn access_method_display_name(&self, oid: Oid) -> Option<String> {
        builtin::ACCESS_METHODS.iter().find(|a| a.oid == oid).map(|a| a.name.to_string()).or_else(|| {
            self.snapshot().user_access_methods().into_iter().find(|a| a.oid == oid).map(|a| a.name)
        })
    }

    /// Whether access method `oid` is a table access method: `heap` or a user-defined one.
    pub fn is_table_access_method(&self, oid: Oid) -> bool {
        oid == 2 || self.snapshot().user_access_methods().iter().any(|a| a.oid == oid && !a.index)
    }
    /// PG `check_default_table_access_method`: what `SET default_table_access_method` accepts.
    pub fn check_default_table_access_method(&self, name: &str) -> Result<()> {
        let refused = |detail: String| {
            let message = format!("invalid value for parameter \"default_table_access_method\": \"{name}\"");
            PgError::new(SqlState::INVALID_PARAMETER_VALUE, message).with_detail(detail)
        };
        if name.is_empty() {
            return Err(refused("\"default_table_access_method\" cannot be empty.".to_string()));
        }
        match self.access_method_oid(name) {
            None => Err(refused(format!("Table access method \"{name}\" does not exist."))),
            Some(oid) if self.is_table_access_method(oid) => Ok(()),
            Some(_) => Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("access method \"{name}\" is not of type TABLE"),
            )),
        }
    }

    // -------------------------------------------------------------- operator families / classes

    pub fn opfamily_info(&self, oid: Oid) -> Option<OpFamilyInfo> {
        if let Some(f) = self.snapshot().user_opfamily(oid) {
            return Some(OpFamilyInfo {
                oid: f.oid,
                method: f.method,
                name: f.name.clone(),
                namespace: f.namespace,
                owner: f.owner,
            });
        }
        if oid < pgarbor_common::FIRST_NORMAL_OID {
            return builtin_opfamilies().into_iter().find(|f| f.oid == oid).map(|f| self.current_opfamily(f));
        }
        None
    }

    /// C symbol of a function compiled into the server: a builtin, or a user function in
    /// `LANGUAGE internal`.
    pub fn internal_symbol(&self, func: Oid) -> Option<&str> {
        if let Some(p) = pgarbor_types::catalog_data::builtin_proc(func) {
            return (p.lang == builtin::LANG_INTERNAL).then_some(p.prosrc);
        }
        self.snapshot().function(func).filter(|f| f.language == builtin::LANG_INTERNAL).map(|f| f.body.as_str())
    }

    pub fn opclass_info(&self, oid: Oid) -> Option<OpClassInfo> {
        if let Some(c) = self.snapshot().user_opclass(oid) {
            return Some(OpClassInfo {
                oid: c.oid,
                method: c.method,
                name: c.name.clone(),
                namespace: c.namespace,
                owner: c.owner,
                family: c.family,
                input_type: c.input_type,
                is_default: c.is_default,
                key_type: c.key_type,
            });
        }
        if oid < pgarbor_common::FIRST_NORMAL_OID {
            return builtin_opclass(oid).map(|c| self.current_opclass(c));
        }
        None
    }

    /// The stored name, schema and owner of a built-in that ALTER changed.
    pub fn builtin_named(&self, oid: Oid) -> Option<&crate::model::BuiltinNamed> {
        match self.snapshot().data().ext.get(&oid) {
            Some(ExtObject::BuiltinNamed(b)) => Some(b),
            _ => None,
        }
    }

    fn current_opfamily(&self, mut f: OpFamilyInfo) -> OpFamilyInfo {
        if let Some(b) = self.builtin_named(f.oid) {
            (f.name, f.namespace, f.owner) = (b.name.clone(), b.namespace, b.owner);
        }
        f
    }

    fn current_opclass(&self, mut c: OpClassInfo) -> OpClassInfo {
        if let Some(b) = self.builtin_named(c.oid) {
            (c.name, c.namespace, c.owner) = (b.name.clone(), b.namespace, b.owner);
        }
        c
    }

    /// All operator families (builtin then user).
    pub fn all_opfamilies(&self) -> Vec<OpFamilyInfo> {
        let mut v: Vec<OpFamilyInfo> = builtin_opfamilies().into_iter().filter(|f| self.snapshot().user_opfamily(f.oid).is_none()).map(|f| self.current_opfamily(f)).collect();
        v.extend(self.snapshot().user_opfamilies().map(|f| OpFamilyInfo {
            oid: f.oid,
            method: f.method,
            name: f.name.clone(),
            namespace: f.namespace,
            owner: f.owner,
        }));
        v
    }

    /// All operator classes (builtin then user).
    pub fn all_opclasses(&self) -> Vec<OpClassInfo> {
        let mut v: Vec<OpClassInfo> = builtin_opclasses().into_iter().map(|c| self.current_opclass(c)).collect();
        v.extend(self.snapshot().user_opclasses().filter_map(|c| self.opclass_info(c.oid)));
        v
    }

    /// PG `get_opfamily_oid(amoid, name, missing_ok=true)`.
    pub fn lookup_opfamily(&self, method: Oid, schema: Option<&str>, name: &str) -> Result<Option<Oid>> {
        let all = self.all_opfamilies();
        for (ns, _) in self.searched_namespaces(schema)? {
            if let Some(f) = all.iter().find(|f| f.namespace == ns && f.method == method && f.name == name) {
                return Ok(Some(f.oid));
            }
        }
        Ok(None)
    }

    /// PG `get_opclass_oid(amoid, name, missing_ok=true)`.
    pub fn lookup_opclass(&self, method: Oid, schema: Option<&str>, name: &str) -> Result<Option<Oid>> {
        let all = self.all_opclasses();
        for (ns, _) in self.searched_namespaces(schema)? {
            if let Some(c) = all.iter().find(|c| c.namespace == ns && c.method == method && c.name == name) {
                return Ok(Some(c.oid));
            }
        }
        Ok(None)
    }

    /// `pg_amop` rows of a family (builtin family: compiled-in rows; user family: its members).
    pub fn family_operators(&self, family: Oid) -> Vec<AmOpEntry> {
        if let Some(f) = self.snapshot().user_opfamily(family) {
            return f.operators.clone();
        }
        builtin::ext_rows::AMOPS
            .iter()
            .filter(|r| r.1 == family)
            .map(|r| AmOpEntry {
                oid: r.0,
                lefttype: r.2,
                righttype: r.3,
                strategy: r.4,
                purpose: r.5,
                operator: r.6,
                sortfamily: r.8,
                opclass: 0,
            })
            .collect()
    }

    /// The families of access method `method` that have `operator` with this strategy number, oldest first.
    pub fn families_of(&self, operator: Oid, method: Oid, strategy: i16) -> Vec<Oid> {
        let search = |purpose: u8| purpose == b's';
        let builtin = builtin::ext_rows::AMOPS.iter().filter(|r| r.6 == operator && r.7 == method && r.4 == strategy && search(r.5) && self.snapshot().user_opfamily(r.1).is_none()).map(|r| r.1);
        let own = |f: &&OpFamily| f.method == method && f.operators.iter().any(|o| o.operator == operator && o.strategy == strategy && search(o.purpose));
        builtin.chain(self.snapshot().user_opfamilies().filter(own).map(|f| f.oid)).collect()
    }

    /// `pg_amproc` rows of a family.
    pub fn family_procs(&self, family: Oid) -> Vec<AmProcEntry> {
        if let Some(f) = self.snapshot().user_opfamily(family) {
            return f.procs.clone();
        }
        builtin::ext_rows::AMPROCS
            .iter()
            .filter(|r| r.1 == family)
            .map(|r| AmProcEntry { oid: r.0, lefttype: r.2, righttype: r.3, procnum: r.4, proc: r.5, opclass: 0 })
            .collect()
    }

    /// Qualified-if-invisible display name for an object in `namespace` (opclass, opfamily,
    /// collation, conversion): visible when the namespace is in the path and no same-named object
    /// earlier in the path (`same_name_ns` lists the namespaces holding that name).
    pub fn ext_display_name(&self, namespace: Oid, name: &str, same_name_ns: &[Oid]) -> String {
        let q = quote_identifier(name).unwrap_or_else(|_| name.to_string());
        let first = self.path().effective.iter().find(|ns| same_name_ns.contains(ns));
        if first == Some(&namespace) {
            return q;
        }
        let ns = self.snapshot().namespace(namespace).map(|n| n.name.clone()).unwrap_or_default();
        format!("{}.{}", quote_identifier(&ns).unwrap_or(ns), q)
    }

    // -------------------------------------------------------------- collations

    /// Collation by OID (builtin or user).
    pub fn collation_info(&self, oid: Oid) -> Option<CollInfo> {
        self.snapshot().collation_info(oid)
    }

    /// Collation usable with the database encoding named `name` in `ns`.
    pub fn collation_in_ns(&self, ns: Oid, name: &str) -> Option<Oid> {
        let encoding = self.database_encoding();
        let icu = crate::ddl::locale::icu_supports_encoding(encoding);
        let usable = |provider: u8, of: i32| if of == -1 { provider != b'i' || icu } else { of == encoding };
        if ns == builtin::PG_CATALOG_NAMESPACE
            && let Some(c) = self.snapshot().builtin_collations().find(|c| c.name == name && usable(c.provider, c.encoding)) {
                return Some(c.oid);
            }
        self.snapshot().user_collations().find(|c| c.namespace == ns && c.name == name && usable(c.provider, c.encoding)).map(|c| c.oid)
    }

    /// PG `CollationIsVisible`.
    pub fn collation_is_visible(&self, oid: Oid) -> bool {
        let Some(c) = self.collation_info(oid) else { return false };
        for ns in &self.path().effective {
            if let Some(found) = self.collation_in_ns(*ns, &c.name) {
                return found == oid;
            }
        }
        false
    }

    /// `quote_identifier(name)`, schema-qualified when the collation is not visible.
    pub fn format_collation(&self, oid: Oid) -> Option<String> {
        let c = self.collation_info(oid)?;
        let q = quote_identifier(&c.name).unwrap_or_else(|_| c.name.clone());
        if self.collation_is_visible(oid) {
            return Some(q);
        }
        let ns = self.snapshot().namespace(c.namespace).map(|n| n.name.clone()).unwrap_or_default();
        Some(format!("{}.{}", quote_identifier(&ns).unwrap_or(ns), q))
    }

    // -------------------------------------------------------------- conversions

    /// Conversion by OID (builtin or user).
    pub fn conversion_info(&self, oid: Oid) -> Option<ConvInfo> {
        if let Some(c) = self.snapshot().user_conversion(oid) {
            return Some(ConvInfo {
                oid: c.oid,
                name: c.name.clone(),
                namespace: c.namespace,
                owner: c.owner,
                for_encoding: c.for_encoding,
                to_encoding: c.to_encoding,
                proc: c.proc,
                is_default: c.is_default,
                builtin: false,
            });
        }
        builtin::ext_rows::CONVERSIONS.iter().find(|c| c.0 == oid).map(|c| ConvInfo {
            oid: c.0,
            name: c.1.to_string(),
            namespace: builtin::PG_CATALOG_NAMESPACE,
            owner: builtin::BOOTSTRAP_SUPERUSER,
            for_encoding: c.2,
            to_encoding: c.3,
            proc: c.4,
            is_default: c.5,
            builtin: true,
        })
    }

    fn conversion_in_ns(&self, ns: Oid, name: &str) -> Option<Oid> {
        if ns == builtin::PG_CATALOG_NAMESPACE
            && let Some(c) = self.snapshot().builtin_conversion_oids().find(|c| c.1 == name) {
                return Some(c.0);
            }
        self.snapshot().user_conversions().find(|c| c.namespace == ns && c.name == name).map(|c| c.oid)
    }

    /// PG `get_conversion_oid(name, missing_ok=true)`.
    pub fn lookup_conversion(&self, schema: Option<&str>, name: &str) -> Result<Option<Oid>> {
        for (ns, _) in self.searched_namespaces(schema)? {
            if let Some(o) = self.conversion_in_ns(ns, name) {
                return Ok(Some(o));
            }
        }
        Ok(None)
    }

    /// Every conversion (builtin then user).
    pub fn all_conversions(&self) -> Vec<ConvInfo> {
        let mut v: Vec<ConvInfo> =
            self.snapshot().builtin_conversion_oids().filter_map(|c| self.conversion_info(c.0)).collect();
        v.extend(self.snapshot().user_conversions().filter_map(|c| self.conversion_info(c.oid)));
        v
    }

    // -------------------------------------------------------------- casts

    /// The `pg_cast` row for (source, target): a user cast wins over nothing; builtin casts and user
    /// casts never coexist for one pair (CREATE CAST refuses an existing pair).
    pub fn find_cast(&self, source: Oid, target: Oid) -> Option<CastInfo> {
        if let Some(c) = self.snapshot().user_casts().find(|c| c.source == source && c.target == target) {
            return Some(CastInfo {
                oid: c.oid,
                source: c.source,
                target: c.target,
                func: c.func,
                context: c.context,
                method: c.method,
                builtin: false,
            });
        }
        catalog_data::CASTS.iter().find(|c| c.source == source && c.target == target).map(|c| CastInfo {
            oid: c.oid,
            source: c.source,
            target: c.target,
            func: c.func,
            context: match c.context {
                CastContext::Implicit => b'i',
                CastContext::Assignment => b'a',
                CastContext::Explicit => b'e',
            },
            method: match c.method {
                CastMethod::Function => b'f',
                CastMethod::Binary => b'b',
                CastMethod::InOut => b'i',
            },
            builtin: true,
        })
    }

    /// Cast by OID (builtin or user).
    pub fn cast_info(&self, oid: Oid) -> Option<CastInfo> {
        if let Some(c) = self.snapshot().user_cast(oid) {
            return self.find_cast(c.source, c.target);
        }
        catalog_data::CASTS.iter().find(|c| c.oid == oid).and_then(|c| self.find_cast(c.source, c.target))
    }

    // -------------------------------------------------------------- extensions

    /// Installed extension OID by name (builtin plpgsql or user).
    pub fn extension_oid(&self, name: &str) -> Option<Oid> {
        if let Some(e) = self.snapshot().user_extensions().find(|e| e.name == name) {
            return Some(e.oid);
        }
        self.snapshot().builtin_extensions().find(|e| e.name == name).map(|e| e.oid)
    }
}

/// 42704 `operator class "x" does not exist for access method "btree"`.
pub fn opclass_does_not_exist(name: &str, am: &str) -> PgError {
    PgError::new(
        SqlState::UNDEFINED_OBJECT,
        format!("operator class \"{name}\" does not exist for access method \"{am}\""),
    )
}

/// 42704 `operator family "x" does not exist for access method "btree"`.
pub fn opfamily_does_not_exist(name: &str, am: &str) -> PgError {
    PgError::new(
        SqlState::UNDEFINED_OBJECT,
        format!("operator family \"{name}\" does not exist for access method \"{am}\""),
    )
}

/// 42704 `access method "x" does not exist`.
pub fn access_method_does_not_exist(name: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("access method \"{name}\" does not exist"))
}

// ------------------------------------------------------------------ descriptions / ownership

impl CatalogEnv {
    /// Display name of an operator class (qualified when not visible: PG `OpclassIsVisible` looks for
    /// the first same-named class of the same access method along the path).
    pub fn format_opclass(&self, oid: Oid) -> Option<String> {
        let c = self.opclass_info(oid)?;
        let holders: Vec<Oid> =
            self.all_opclasses().iter().filter(|o| o.method == c.method && o.name == c.name).map(|o| o.namespace).collect();
        Some(self.ext_display_name(c.namespace, &c.name, &holders))
    }

    /// Display name of an operator family (PG `OpfamilyIsVisible`).
    pub fn format_opfamily(&self, oid: Oid) -> Option<String> {
        let f = self.opfamily_info(oid)?;
        let holders: Vec<Oid> =
            self.all_opfamilies().iter().filter(|o| o.method == f.method && o.name == f.name).map(|o| o.namespace).collect();
        Some(self.ext_display_name(f.namespace, &f.name, &holders))
    }

    /// Display name of a conversion (PG `ConversionIsVisible`).
    pub fn format_conversion(&self, oid: Oid) -> Option<String> {
        let c = self.conversion_info(oid)?;
        let holders: Vec<Oid> = self.all_conversions().iter().filter(|o| o.name == c.name).map(|o| o.namespace).collect();
        Some(self.ext_display_name(c.namespace, &c.name, &holders))
    }

    /// PG `getOpFamilyDescription`: `operator family x for access method btree`.
    pub fn opfamily_description(&self, oid: Oid) -> Option<String> {
        let f = self.opfamily_info(oid)?;
        let am = self.access_method_display_name(f.method)?;
        Some(format!("operator family {} for access method {am}", self.format_opfamily(oid)?))
    }

    /// `pg_amop` / `pg_amproc` row by OID with its family (builtin rows included).
    pub fn amop_row(&self, oid: Oid) -> Option<(Oid, AmOpEntry)> {
        if let Some((f, true)) = self.snapshot().amop_owner(oid) {
            return f.operators.iter().find(|o| o.oid == oid).map(|o| (f.oid, o.clone()));
        }
        builtin::ext_rows::AMOPS.iter().find(|r| r.0 == oid).map(|r| {
            (
                r.1,
                AmOpEntry {
                    oid: r.0,
                    lefttype: r.2,
                    righttype: r.3,
                    strategy: r.4,
                    purpose: r.5,
                    operator: r.6,
                    sortfamily: r.8,
                    opclass: 0,
                },
            )
        })
    }

    pub fn amproc_row(&self, oid: Oid) -> Option<(Oid, AmProcEntry)> {
        if let Some((f, false)) = self.snapshot().amop_owner(oid) {
            return f.procs.iter().find(|p| p.oid == oid).map(|p| (f.oid, p.clone()));
        }
        builtin::ext_rows::AMPROCS.iter().find(|r| r.0 == oid).map(|r| {
            (r.1, AmProcEntry { oid: r.0, lefttype: r.2, righttype: r.3, procnum: r.4, proc: r.5, opclass: 0 })
        })
    }
}
