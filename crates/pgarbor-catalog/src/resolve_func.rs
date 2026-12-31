//! Function, role, collation, visibility, and display-name resolution for [`CatalogEnv`].
//! Split out of [`super`] (`resolve.rs`).
use super::PINNED_FUNCTION;
use crate::env::CatalogEnv;
use crate::model::ArgMode;
use crate::stored_names::NameUse;
use pgarbor_common::{Oid, Result};
use pgarbor_types::catalog_data::{self, BuiltinProc};
use pgarbor_types::registry;
use pgarbor_types::resolve::func::FuncCandidate;

/// `any` pseudo-type (VARIADIC "any" keeps 2276 as its element type).
const ANY_OID: Oid = 2276;

impl CatalogEnv {
    /// The one candidate that a schema name made of [`PINNED_FUNCTION`] and an OID stands for: the user function
    /// of that OID, whatever else has its name. USAGE on its schema is checked as for a call that names it.
    fn pinned_candidate(&self, oid: Oid, name: &str) -> Result<Vec<FuncCandidate>> {
        let schema = self.snapshot().function(oid).and_then(|f| self.snapshot().namespace(f.namespace));
        let Some(schema) = schema.map(|n| n.name.clone()) else { return Ok(Vec::new()) };
        let mut candidates = self.function_candidates(Some(&schema), name)?;
        candidates.retain(|c| c.oid == oid);
        Ok(candidates)
    }

    /// Candidate functions/procedures/aggregates named `name` (module docs).
    // CONTRACT
    pub fn function_candidates(&self, schema: Option<&str>, name: &str) -> Result<Vec<FuncCandidate>> {
        if let Some(oid) = schema.and_then(|s| s.strip_prefix(PINNED_FUNCTION)).and_then(|s| s.parse::<Oid>().ok()) {
            return self.pinned_candidate(oid, name);
        }
        // (namespace, path_pos) pairs to search.
        let searched: Vec<(Oid, u32)> = match schema {
            Some(s) => {
                let ns = self.namespace_for_use(s)?;
                vec![(ns, 0)]
            }
            None => self.path().routine_path().enumerate().map(|(i, ns)| (ns, i as u32)).collect(),
        };
        let pos_of = |ns: Oid| searched.iter().find(|(n, _)| *n == ns).map(|(_, p)| *p);

        let mut raw: Vec<FuncCandidate> = Vec::new();
        for p in catalog_data::procs_named(name) {
            if self.snapshot().builtin_dropped(p.oid) {
                continue;
            }
            if let Some(path_pos) = pos_of(p.namespace) {
                raw.push(FuncCandidate {
                    oid: p.oid,
                    name: p.name.to_string(),
                    arg_types: p.arg_types.to_vec(),
                    arg_names: builtin_in_arg_names(p),
                    variadic: p.variadic,
                    ndefaults: p.ndefaults,
                    ret: p.ret,
                    retset: p.retset,
                    kind: p.kind,
                    path_pos,
                });
            }
        }
        // In stored text an unqualified user function is one of the recorded dependencies.
        let mut user: Vec<(&crate::model::Function, u32)> = Vec::new();
        match self.stored_deps(crate::model::ObjClass::Proc).filter(|_| schema.is_none()) {
            Some(deps) => {
                let found: Vec<(Oid, Oid)> = deps
                    .iter()
                    .filter_map(|oid| self.snapshot().function(*oid))
                    .filter(|f| f.name == name)
                    .map(|f| (f.oid, f.namespace))
                    .collect();
                for oid in self.unqualified_candidates(name, found, NameUse::Function) {
                    user.extend(self.snapshot().function(oid).map(|f| (f, 0)));
                }
                // A recorded function wins over a builtin of the same signature.
                if !user.is_empty() {
                    for c in &mut raw {
                        c.path_pos = 1;
                    }
                }
            }
            None => {
                for (ns, path_pos) in &searched {
                    user.extend(self.snapshot().functions_in_namespace(*ns, name).into_iter().map(|f| (f, *path_pos)));
                }
            }
        }
        for (f, path_pos) in user {
            let variadic = f
                .args
                .iter()
                .find(|a| a.mode == ArgMode::Variadic)
                .map(|a| {
                    if a.type_oid == ANY_OID {
                        ANY_OID
                    } else {
                        registry::polymorphic_variadic_element(a.type_oid)
                            .or_else(|| registry::element_type_of(self, a.type_oid))
                            .unwrap_or(0)
                    }
                })
                .unwrap_or(0);
            raw.push(FuncCandidate {
                oid: f.oid,
                name: f.name.clone(),
                arg_types: f.in_arg_types(),
                arg_names: f
                    .args
                    .iter()
                    .filter(|a| matches!(a.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic))
                    .map(|a| a.name.clone())
                    .collect(),
                variadic,
                ndefaults: f.n_defaults(),
                ret: f.ret,
                retset: f.retset,
                kind: f.kind.to_types(),
                path_pos,
            });
        }

        // PG FuncnameGetCandidates: of two functions with identical input argument types the one
        // earlier in the search path hides the later one.
        let mut out: Vec<FuncCandidate> = Vec::with_capacity(raw.len());
        for c in raw {
            match out.iter_mut().find(|e| e.arg_types == c.arg_types && e.path_pos != c.path_pos) {
                Some(existing) => {
                    if c.path_pos < existing.path_pos {
                        *existing = c;
                    }
                }
                None => out.push(c),
            }
        }
        out.sort_by_key(|c| c.path_pos);
        Ok(out)
    }

    /// Role OID by name, or 42704 `role "x" does not exist`.
    // CONTRACT
    pub fn role_oid(&self, name: &str) -> Result<Oid> {
        self.snapshot().role_by_name(name).map(|r| r.oid).ok_or_else(|| crate::errors::role_does_not_exist(name))
    }

    /// Collation OID by possibly-qualified name (module docs).
    // CONTRACT
    pub fn collation_oid(&self, schema: Option<&str>, name: &str) -> Result<Oid> {
        // Builtin pg_catalog collations and user collations (amendment pgarbor-catalog-09).
        let find = |ns: Oid| -> Option<Oid> { self.collation_in_ns(ns, name) };
        match schema {
            Some(s) => {
                let ns = self.namespace_for_use(s)?;
                find(ns).ok_or_else(|| crate::errors::collation_does_not_exist(&format!("{s}.{name}"), self.database_encoding()))
            }
            None => {
                if let Some(deps) = self.stored_deps(crate::model::ObjClass::Collation) {
                    // Definitions stored before collations were recorded have none: take the
                    // only user collation of that name then, unless a builtin has the name.
                    let legacy = deps.is_empty() && find(crate::builtin::PG_CATALOG_NAMESPACE).is_none();
                    let found = self
                        .snapshot()
                        .user_collations()
                        .filter(|c| c.name == name && (legacy || deps.contains(&c.oid)))
                        .map(|c| (c.oid, c.namespace))
                        .collect();
                    if let Some(oid) = self.unique_stored(name, found, NameUse::Collation)? {
                        return Ok(oid);
                    }
                }
                for ns in &self.path().effective {
                    if let Some(o) = find(*ns) {
                        return Ok(o);
                    }
                }
                Err(crate::errors::collation_does_not_exist(name, self.database_encoding()))
            }
        }
    }

    /// PG `RelationIsVisible` for any pg_class OID (false for unknown OIDs).
    // CONTRACT
    pub fn relation_is_visible(&self, oid: Oid) -> Result<bool> {
        let name = match self.snapshot().class_identity(oid) {
            Some((_, name, _)) => name,
            None => return Ok(false),
        };
        // The first same-named object along the path wins; visible iff that is `oid`.
        for ns in &self.path().effective_for_relations {
            if let Some(c) = self.class_in_ns(*ns, name) {
                return Ok(c.oid() == oid);
            }
        }
        Ok(false)
    }

    /// PG `TypeIsVisible` (builtin or user type).
    // CONTRACT
    pub fn type_is_visible(&self, oid: Oid) -> Result<bool> {
        let name = match self.type_identity(oid) {
            Some((_, name)) => name,
            None => return Ok(false),
        };
        for ns in &self.path().effective {
            if let Some(t) = self.type_in_ns(*ns, &name) {
                return Ok(t == oid);
            }
        }
        Ok(false)
    }

    /// PG `FunctionIsVisible` (builtin or user function).
    // CONTRACT
    pub fn function_is_visible(&self, oid: Oid) -> Result<bool> {
        let (ns, name, args): (Oid, String, Vec<Oid>) = if let Some(p) = catalog_data::builtin_proc(oid) {
            (p.namespace, p.name.to_string(), p.arg_types.to_vec())
        } else if let Some(f) = self.snapshot().function(oid) {
            (f.namespace, f.name.clone(), f.in_arg_types())
        } else {
            return Ok(false);
        };
        let path: Vec<Oid> = self.path().routine_path().collect();
        let Some(pos) = path.iter().position(|n| *n == ns) else { return Ok(false) };
        for earlier in &path[..pos] {
            if catalog_data::procs_named(&name).any(|p| p.namespace == *earlier && p.arg_types == args.as_slice()) {
                return Ok(false);
            }
            if self.snapshot().functions_in_namespace(*earlier, &name).iter().any(|f| f.in_arg_types() == args) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Display name of a pg_class object: `t`, `"Mixed"`, `other_schema.t` (module docs).
    /// Unknown OID → XX000 `cache lookup failed for relation <oid>`.
    // CONTRACT
    pub fn qualified_class_name(&self, oid: Oid) -> Result<String> {
        self.qualified_class_name_with(oid, false)
    }

    /// Like [`Self::qualified_class_name`], honoring `quote_all_identifiers` when `quote_all` is true.
    pub fn qualified_class_name_with(&self, oid: Oid, quote_all: bool) -> Result<String> {
        let (ns, name, _) =
            self.snapshot().class_identity(oid).ok_or_else(|| crate::errors::cache_lookup_failed("relation", oid))?;
        let quoted = pgarbor_types::text::format::quote_identifier_with(name, quote_all)?;
        if self.relation_is_visible(oid)? {
            return Ok(quoted);
        }
        let ns_name = self
            .snapshot()
            .namespace(ns)
            .map(|n| n.name.as_str())
            .ok_or_else(|| crate::errors::cache_lookup_failed("namespace", ns))?;
        Ok(format!("{}.{}", pgarbor_types::text::format::quote_identifier_with(ns_name, quote_all)?, quoted))
    }

    /// Schema-qualified-if-invisible name of a namespace object for messages and descriptions:
    /// returns `Some(schema_name)` when the schema is NOT in the search path (PG
    /// `getObjectDescription` qualifies with `quote_identifier(schema)` only then), else None.
    // CONTRACT
    pub fn schema_qualifier(&self, namespace: Oid, name: &str, for_relation: bool) -> Result<Option<String>> {
        let path: &[Oid] = if for_relation { &self.path().effective_for_relations } else { &self.path().effective };
        let in_path = path.contains(&namespace);
        // A relation shadowed by an earlier same-named relation must be qualified too.
        let hidden = in_path
            && for_relation
            && path.iter().take_while(|n| **n != namespace).any(|n| self.class_in_ns(*n, name).is_some());
        if in_path && !hidden {
            return Ok(None);
        }
        let ns_name = self
            .snapshot()
            .namespace(namespace)
            .map(|n| n.name.clone())
            .ok_or_else(|| crate::errors::cache_lookup_failed("namespace", namespace))?;
        Ok(Some(ns_name))
    }
}

/// `proargnames` restricted to the IN-style arguments (`proargtypes`), "" when unnamed.
fn builtin_in_arg_names(p: &BuiltinProc) -> Vec<String> {
    let n = p.arg_types.len();
    if p.arg_names.is_empty() {
        return vec![String::new(); n];
    }
    let mut v: Vec<String> = Vec::with_capacity(n);
    if p.arg_modes.is_empty() {
        for i in 0..n {
            v.push(p.arg_names.get(i).map(|s| s.to_string()).unwrap_or_default());
        }
    } else {
        for (i, m) in p.arg_modes.iter().enumerate() {
            if matches!(m, b'i' | b'b' | b'v') {
                v.push(p.arg_names.get(i).map(|s| s.to_string()).unwrap_or_default());
            }
        }
        v.resize(n, String::new());
    }
    v
}
