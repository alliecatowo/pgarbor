//! Snapshot construction: merge builtins with persisted objects and build every secondary index of
//! `SnapshotIndexes`. Lease CAT-02.
//!
//! ## `CatalogSnapshot::build(version, data)`
//! 1. **Namespaces**: insert the builtin schemas from `builtin::NAMESPACES` EXCEPT `public` (2200)
//!    as `Namespace{oid, name, owner, acl: parse_acl_text(acl)}`; then every `data.namespaces`
//!    entry (persisted `public` included). `namespace_by_name` maps name → oid.
//! 2. **Roles**: builtin `builtin::ROLES` except `postgres` (10) when the data has it, as `Role` (password None,
//!    valid_until None, config empty), then `data.roles`. `role_by_name`.
//! 3. **Databases**: builtin `builtin::DATABASES` except `postgres` (5) as `Database`
//!    (acl parsed, locale from the row, config empty), then `data.databases`. `database_by_name`.
//! 4. **pg_class names** (`class_by_name`): every `builtin::SYSTEM_RELS` row
//!    ((namespace, name) → `Relation(oid)` for kinds r/v, `SystemIndex(oid)` for kind i); then user
//!    relations, indexes, sequences. A duplicate (namespace, name) among persisted objects is
//!    corruption: XX001 `duplicate catalog entry for relation "<ns oid>.<name>"`.
//! 5. **User types** (`type_by_name`, `user_types`): for each `TypeObj`: (ns, name) → oid
//!    (`UserTypeRef::Type`), and its array (ns, `array_name`) → array_type (`TypeArray(oid)`), where
//!    the array name is `obj.array_type_name.clone().unwrap_or_else(|| naming::array_type_name(&name))`
//!    (CAT-06; the writer stores a non-canonical name only after a collision).
//!    For each relation with `kind.has_rowtype()`: (ns, relname) → rowtype (`RowType(rel oid)`) and
//!    the array name (same rule) → array_type (`RowTypeArray(rel oid)`). A duplicate (ns, typname)
//!    among persisted objects → XX001 `duplicate catalog entry for type "<ns oid>.<name>"`.
//! 6. **Per-table lists**: `indexes_by_table` (index.table), `constraints_by_table`
//!    (constraint.table != 0), `constraints_by_domain` (constraint.domain != 0), `fks_referencing`
//!    (`fk.ref_table`), `sequences_by_owner` (`owned_by`), all vectors sorted ascending by OID.
//! 7. **Functions**: `functions_by_name` ((namespace, name) → oids sorted).
//! 8. **Reverse maps**: `enum_label_owner` (each `EnumLabelDef.oid` → type oid), `attrdef_owner`
//!    (each `Column.default.oid` → (rel, attnum)).
//! 9. **Validation (cheap, fail closed)**: every object's `namespace` exists, every index/constraint
//!    `table` exists, otherwise XX001 `catalog is corrupt: <kind> <oid> references missing <what> <oid>`.
//!    Unknown roles as owners are NOT errors (PG prints `unknown (OID=n)`).
//!
//! Complexity: O(n log n) in the number of objects; called once per catalog version.
//!
//! ## `parse_acl_text`
//! Parses PG `aclitem[]` text (`{postgres=UC/postgres,=U/postgres}`, also with `*` grant options and
//! double-quoted role names) into `Acl`, resolving role names through `role_oid`. `None`/empty input →
//! Ok(None); `{}` → Some(empty). Unknown role name → XX000 `unknown role "<name>" in builtin acl`.
use super::core::*;
use crate::builtin;
use crate::data::CatalogData;
use crate::model::{Acl, AclItem, Database, ExtObject, Namespace, ObjClass, Role, Tablespace, TypeDef, ACL_ALL_RIGHTS_STR};
use crate::naming;
use crate::persist::CatalogVersion;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

/// Pre-parsed builtin catalog rows cloned into each snapshot instead of re-parsing ACL strings.
struct BuiltinDefaults {
    namespaces: HashMap<Oid, Namespace>,
    namespace_by_name: HashMap<String, Oid>,
    roles: HashMap<Oid, Role>,
    role_by_name: HashMap<String, Oid>,
    databases: HashMap<Oid, Database>,
    database_by_name: HashMap<String, Oid>,
    tablespaces: BTreeMap<Oid, Tablespace>,
}

fn init_builtin_defaults() -> Result<BuiltinDefaults> {
    let builtin_role_oid = |name: &str| builtin::ROLES.iter().find(|r| r.name == name).map(|r| r.oid);

    let mut namespaces = HashMap::with_capacity(builtin::NAMESPACES.len());
    let mut namespace_by_name = HashMap::with_capacity(builtin::NAMESPACES.len());
    for n in builtin::NAMESPACES.iter().filter(|n| n.oid != builtin::PUBLIC_NAMESPACE) {
        let acl = parse_acl_text(n.acl, &builtin_role_oid)?;
        let ns = Namespace { oid: n.oid, name: n.name.to_string(), owner: n.owner, acl };
        namespace_by_name.insert(ns.name.clone(), ns.oid);
        namespaces.insert(ns.oid, ns);
    }

    let mut roles = HashMap::with_capacity(builtin::ROLES.len());
    let mut role_by_name = HashMap::with_capacity(builtin::ROLES.len());
    for r in builtin::ROLES.iter() {
        let role = Role {
            oid: r.oid,
            name: r.name.to_string(),
            superuser: r.superuser,
            inherit: r.inherit,
            create_role: r.create_role,
            create_db: r.create_db,
            can_login: r.can_login,
            replication: r.replication,
            bypass_rls: r.bypass_rls,
            conn_limit: r.conn_limit,
            password: None,
            valid_until: None,
            config: Vec::new(),
            superuser_config: Vec::new(),
        };
        role_by_name.insert(role.name.clone(), role.oid);
        roles.insert(role.oid, role);
    }

    let mut databases = HashMap::with_capacity(builtin::DATABASES.len());
    let mut database_by_name = HashMap::with_capacity(builtin::DATABASES.len());
    for d in builtin::DATABASES.iter().filter(|d| d.oid != builtin::POSTGRES_DATABASE) {
        let acl = parse_acl_text(d.acl, &builtin_role_oid)?;
        let db = Database {
            oid: d.oid,
            name: d.name.to_string(),
            owner: d.owner,
            encoding: d.encoding,
            locale_provider: d.locale_provider,
            is_template: d.is_template,
            allow_conn: d.allow_conn,
            conn_limit: d.conn_limit,
            collate: d.collate.to_string(),
            ctype: d.ctype.to_string(),
            locale: d.locale.map(|s| s.to_string()),
            acl,
            config: Vec::new(),
            superuser_config: Vec::new(),
            icu_rules: d.icu_rules.map(str::to_string),
            coll_version: d.coll_version.map(str::to_string),
            frozen_xid: 0,
            catalog_frozen_xid: 0,
            tablespace: d.tablespace,
        };
        database_by_name.insert(db.name.clone(), db.oid);
        databases.insert(db.oid, db);
    }

    let mut tablespaces = BTreeMap::new();
    for t in builtin::TABLESPACES {
        tablespaces.insert(
            t.oid,
            Tablespace { oid: t.oid, name: t.name.to_string(), owner: t.owner, acl: None, options: Vec::new() },
        );
    }

    Ok(BuiltinDefaults {
        namespaces,
        namespace_by_name,
        roles,
        role_by_name,
        databases,
        database_by_name,
        tablespaces,
    })
}

fn builtin_defaults() -> Result<&'static BuiltinDefaults> {
    static DEFAULTS: OnceLock<Result<BuiltinDefaults>> = OnceLock::new();
    match DEFAULTS.get_or_init(init_builtin_defaults) {
        Ok(d) => Ok(d),
        Err(e) => Err(e.clone()),
    }
}

fn corrupt(kind: &str, oid: Oid, what: &str, target: Oid) -> PgError {
    PgError::new(
        SqlState::DATA_CORRUPTED,
        format!("catalog is corrupt: {kind} {oid} references missing {what} {target}"),
    )
}

fn insert_class(idx: &mut SnapshotIndexes, ns: Oid, name: &str, c: ClassRef) -> Result<()> {
    let dup_builtin = builtin_class_by_name().contains_key(&(ns, name));
    if dup_builtin || idx.class_by_name.entry(ns).or_default().insert(name.to_string(), c).is_some() {
        return Err(PgError::new(
            SqlState::DATA_CORRUPTED,
            format!("duplicate catalog entry for relation \"{ns}.{name}\""),
        ));
    }
    Ok(())
}

fn insert_type(idx: &mut SnapshotIndexes, ns: Oid, name: &str, oid: Oid, r: UserTypeRef) -> Result<()> {
    if idx.type_by_name.insert((ns, name.to_string()), oid).is_some() {
        return Err(PgError::new(
            SqlState::DATA_CORRUPTED,
            format!("duplicate catalog entry for type \"{ns}.{name}\""),
        ));
    }
    idx.user_types.insert(oid, r);
    Ok(())
}

// Bound all recursive metadata resolution, including domain -> array -> element edges.
// See accepted amendment pgarbor-catalog-06-domain-graph-safety.
const MAX_TYPE_RESOLUTION_DEPTH: usize = 64;

fn validate_type_graph(data: &CatalogData, idx: &SnapshotIndexes) -> Result<()> {
    for &start in idx.user_types.keys() {
        let mut seen = std::collections::HashSet::new();
        let mut oid = start;
        loop {
            if pgarbor_types::catalog_data::builtin_type(oid).is_some() {
                break;
            }
            if !seen.insert(oid) {
                return Err(PgError::corruption(format!("catalog is corrupt: type {start} has a cyclic base type")));
            }
            if seen.len() > MAX_TYPE_RESOLUTION_DEPTH {
                return Err(PgError::corruption(format!("catalog is corrupt: type {start} exceeds the type resolution depth limit")));
            }
            match idx.user_types.get(&oid) {
                Some(UserTypeRef::Type(t)) => {
                    let ty = data.types.get(t).ok_or_else(|| corrupt("type", start, "type", *t))?;
                    match &ty.def {
                        TypeDef::Domain { base, .. } => oid = base.oid,
                        TypeDef::Range(r) => oid = r.subtype,
                        TypeDef::Multirange { range, .. } => oid = *range,
                        TypeDef::Enum { .. } | TypeDef::Shell | TypeDef::Base(_) => break,
                    }
                }
                Some(UserTypeRef::TypeArray(element)) => oid = *element,
                Some(UserTypeRef::RowType(_)) | Some(UserTypeRef::RowTypeArray(_)) => break,
                None => return Err(corrupt("type", start, "base type", oid)),
            }
        }
    }
    Ok(())
}

fn sort_lists<K>(map: &mut HashMap<K, Vec<Oid>>) {
    for v in map.values_mut() {
        v.sort_unstable();
        v.dedup();
    }
}

impl CatalogSnapshot {
    /// Build a snapshot (see module docs).
    // CONTRACT
    pub fn build(version: CatalogVersion, data: CatalogData) -> Result<CatalogSnapshot> {
        let defaults = builtin_defaults()?;
        let mut idx = SnapshotIndexes {
            namespaces: defaults.namespaces.clone(),
            ..Default::default()
        };
        for obj in data.ext.values() {
            if let ExtObject::BuiltinSchemaAcl(a) = obj
                && let Some(n) = idx.namespaces.get_mut(&a.oid) {
                    n.acl = Some(a.acl.clone());
                }
        }
        if data.namespaces.is_empty() {
            idx.namespace_by_name = defaults.namespace_by_name.clone();
        } else {
            for n in data.namespaces.values() {
                idx.namespaces.insert(n.oid, n.clone());
            }
            idx.namespace_by_name.reserve(idx.namespaces.len());
            for n in idx.namespaces.values() {
                idx.namespace_by_name.insert(n.name.clone(), n.oid);
            }
        }

        // 2. roles. The bootstrap superuser is a row of the data; a database whose data holds no row for it still
        // knows it as its builtin default (roles are cluster-wide, so every session connects as one).
        idx.roles = defaults.roles.clone();
        if data.roles.is_empty() {
            idx.role_by_name = defaults.role_by_name.clone();
        } else {
            for r in data.roles.values() {
                idx.roles.insert(r.oid, r.clone());
            }
            idx.role_by_name.reserve(idx.roles.len());
            for r in idx.roles.values() {
                idx.role_by_name.insert(r.name.clone(), r.oid);
            }
        }

        // 3. databases
        idx.databases = defaults.databases.clone();
        if data.databases.is_empty() {
            idx.database_by_name = defaults.database_by_name.clone();
        } else {
            for d in data.databases.values() {
                idx.databases.insert(d.oid, d.clone());
            }
            idx.database_by_name.reserve(idx.databases.len());
            for d in idx.databases.values() {
                idx.database_by_name.insert(d.name.clone(), d.oid);
            }
        }

        // A built-in tablespace's ACL that GRANT changed before its row was persisted lives in the built-in
        // object ACL; the persisted row below takes precedence once one is written.
        idx.tablespaces = defaults.tablespaces.clone();
        for obj in data.ext.values() {
            if let ExtObject::BuiltinObjectAcl(a) = obj
                && a.class == ObjClass::Tablespace
                    && let Some(t) = idx.tablespaces.get_mut(&a.oid)
                        && t.acl.is_none() {
                            t.acl = Some(a.acl.clone());
                        }
        }
        for t in data.tablespaces.values() {
            idx.tablespaces.insert(t.oid, t.clone());
        }

        // 4. pg_class names (builtin::SYSTEM_RELS are served from the OnceLock map).
        for r in data.relations.values() {
            insert_class(&mut idx, r.namespace, &r.name, ClassRef::Relation(r.oid))?;
        }
        for i in data.indexes.values() {
            insert_class(&mut idx, i.namespace, &i.name, ClassRef::Index(i.oid))?;
        }
        for s in data.sequences.values() {
            insert_class(&mut idx, s.namespace, &s.name, ClassRef::Sequence(s.oid))?;
        }

        // 5. user types
        for t in data.types.values() {
            insert_type(&mut idx, t.namespace, &t.name, t.oid, UserTypeRef::Type(t.oid))?;
            if t.array_type != 0 {
                let an = t.array_type_name.clone().unwrap_or_else(|| naming::array_type_name(&t.name));
                insert_type(&mut idx, t.namespace, &an, t.array_type, UserTypeRef::TypeArray(t.oid))?;
            }
        }
        for r in data.relations.values().filter(|r| r.kind.has_rowtype()) {
            if r.rowtype != 0 {
                insert_type(&mut idx, r.namespace, &r.name, r.rowtype, UserTypeRef::RowType(r.oid))?;
            }
            if r.array_type != 0 {
                let an = r.array_type_name.clone().unwrap_or_else(|| naming::array_type_name(&r.name));
                insert_type(&mut idx, r.namespace, &an, r.array_type, UserTypeRef::RowTypeArray(r.oid))?;
            }
        }

        // 6. per-table lists
        for i in data.indexes.values() {
            idx.indexes_by_table.entry(i.table).or_default().push(i.oid);
        }
        for c in data.constraints.values() {
            if c.table != 0 {
                idx.constraints_by_table.entry(c.table).or_default().push(c.oid);
            }
            if c.domain != 0 {
                idx.constraints_by_domain.entry(c.domain).or_default().push(c.oid);
            }
            if let Some(fk) = &c.fk {
                idx.fks_referencing.entry(fk.ref_table).or_default().push(c.oid);
            }
        }
        for t in data.triggers.values() {
            idx.triggers_by_table.entry(t.relation).or_default().push(t.oid);
        }
        for list in idx.triggers_by_table.values_mut() {
            list.sort_by(|a, b| data.triggers[a].name.cmp(&data.triggers[b].name));
        }
        for s in data.sequences.values() {
            if let Some(owner) = s.owned_by {
                idx.sequences_by_owner.entry(owner).or_default().push(s.oid);
            }
        }
        for (table, index) in crate::builtin::system_toasts::system_toasts() {
            insert_class(&mut idx, table.namespace, &table.name, ClassRef::Relation(table.oid))?;
            insert_class(&mut idx, index.namespace, &index.name, ClassRef::Index(index.oid))?;
            idx.indexes_by_table.entry(table.oid).or_default().push(index.oid);
        }
        for (table, index) in data.relations.values().filter_map(|r| r.toast_objects()) {
            insert_class(&mut idx, table.namespace, &table.name, ClassRef::Relation(table.oid))?;
            insert_class(&mut idx, index.namespace, &index.name, ClassRef::Index(index.oid))?;
            idx.indexes_by_table.entry(table.oid).or_default().push(index.oid);
            idx.toast_tables.insert(table.oid, table);
            idx.toast_indexes.insert(index.oid, index);
        }
        for object in data.ext.values() {
            let crate::model::ExtObject::BuiltinRelationAcl(a) = object else { continue };
            let base = crate::builtin::builtin_relation(a.oid)
                .or_else(|| crate::builtin::system_toasts::system_toast_table(a.oid));
            if let Some(mut rel) = base.cloned() {
                a.apply_to(&mut rel);
                idx.regranted.insert(a.oid, rel);
            }
        }
        sort_lists(&mut idx.indexes_by_table);
        sort_lists(&mut idx.constraints_by_table);
        sort_lists(&mut idx.constraints_by_domain);
        sort_lists(&mut idx.fks_referencing);
        sort_lists(&mut idx.sequences_by_owner);

        // 7. functions
        for f in data.functions.values() {
            idx.functions_by_name.entry((f.namespace, f.name.clone())).or_default().push(f.oid);
        }
        sort_lists(&mut idx.functions_by_name);

        // 8. reverse maps
        for t in data.types.values() {
            if let TypeDef::Enum { labels } = &t.def {
                for l in labels {
                    idx.enum_label_owner.insert(l.oid, t.oid);
                }
            }
        }
        for r in data.relations.values() {
            for c in &r.columns {
                if let Some(d) = &c.default {
                    idx.attrdef_owner.insert(d.oid, (r.oid, c.attnum));
                }
            }
        }

        // 9. validation
        for r in data.relations.values() {
            if !idx.namespaces.contains_key(&r.namespace) {
                return Err(corrupt("relation", r.oid, "namespace", r.namespace));
            }
        }
        for i in data.indexes.values() {
            if !idx.namespaces.contains_key(&i.namespace) {
                return Err(corrupt("index", i.oid, "namespace", i.namespace));
            }
            if !data.relations.contains_key(&i.table) {
                return Err(corrupt("index", i.oid, "table", i.table));
            }
        }
        for s in data.sequences.values() {
            if !idx.namespaces.contains_key(&s.namespace) {
                return Err(corrupt("sequence", s.oid, "namespace", s.namespace));
            }
        }
        for t in data.types.values() {
            if !idx.namespaces.contains_key(&t.namespace) {
                return Err(corrupt("type", t.oid, "namespace", t.namespace));
            }
        }
        for f in data.functions.values() {
            if !idx.namespaces.contains_key(&f.namespace) {
                return Err(corrupt("function", f.oid, "namespace", f.namespace));
            }
        }
        for t in data.triggers.values() {
            if !data.relations.contains_key(&t.relation) {
                return Err(corrupt("trigger", t.oid, "table", t.relation));
            }
        }
        for c in data.constraints.values() {
            if !idx.namespaces.contains_key(&c.namespace) {
                return Err(corrupt("constraint", c.oid, "namespace", c.namespace));
            }
            if c.table != 0 && !data.relations.contains_key(&c.table) {
                return Err(corrupt("constraint", c.oid, "table", c.table));
            }
            if c.domain != 0 && !data.types.contains_key(&c.domain) {
                return Err(corrupt("constraint", c.oid, "type", c.domain));
            }
        }

        validate_type_graph(&data, &idx)?;
        Ok(CatalogSnapshot::from_parts(version, data, idx))
    }

    /// A snapshot with only builtin objects (no persisted rows, version ZERO): useful before bootstrap
    /// and in unit tests.
    pub fn builtin_only() -> Result<CatalogSnapshot> {
        CatalogSnapshot::build(CatalogVersion::ZERO, CatalogData::default())
    }
}

fn malformed(text: &str) -> PgError {
    PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, format!("malformed aclitem array literal: \"{text}\""))
}

/// Split the inside of `{...}` into raw elements (array-level quoting removed from fully quoted
/// elements; inner quotes of unquoted elements are kept for the item parser).
fn split_array_elements(inner: &str, whole: &str) -> Result<Vec<String>> {
    let chars: Vec<char> = inner.chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        while i < n && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= n {
            break;
        }
        // A fully quoted element: "..." followed by ',' or the end.
        if chars[i] == '"' {
            let mut j = i + 1;
            let mut s = String::new();
            let mut closed = false;
            while j < n {
                match chars[j] {
                    '\\' if j + 1 < n => {
                        s.push(chars[j + 1]);
                        j += 2;
                    }
                    '"' => {
                        closed = true;
                        j += 1;
                        break;
                    }
                    c => {
                        s.push(c);
                        j += 1;
                    }
                }
            }
            if closed {
                let mut k = j;
                while k < n && chars[k].is_whitespace() {
                    k += 1;
                }
                if k >= n || chars[k] == ',' {
                    out.push(s);
                    if k < n {
                        if k + 1 >= n {
                            return Err(malformed(whole));
                        }
                        i = k + 1;
                    } else {
                        i = k;
                    }
                    continue;
                }
            }
        }
        // An unquoted element: read to the next top-level comma.
        let mut s = String::new();
        let mut in_q = false;
        while i < n {
            let c = chars[i];
            if c == '"' {
                in_q = !in_q;
                s.push(c);
            } else if c == '\\' && i + 1 < n {
                s.push(chars[i + 1]);
                i += 1;
            } else if c == ',' && !in_q {
                break;
            } else {
                s.push(c);
            }
            i += 1;
        }
        if in_q {
            return Err(malformed(whole));
        }
        out.push(s.trim().to_string());
        if i < n {
            i += 1; // skip the comma
            if i >= n {
                return Err(malformed(whole));
            }
        }
    }
    Ok(out)
}

/// Read a role name, optionally double-quoted with `""` escapes. Unquoted names run up to `stop`
/// (or the end when `None`). Returns the name and the remaining text.
fn read_role_name(s: &str, stop: Option<char>) -> Option<(String, &str)> {
    let s = s.trim_start();
    if let Some(rest) = s.strip_prefix('"') {
        let mut name = String::new();
        let mut it = rest.char_indices().peekable();
        while let Some((pos, c)) = it.next() {
            if c == '"' {
                if let Some(&(_, '"')) = it.peek() {
                    name.push('"');
                    it.next();
                } else {
                    return Some((name, &rest[pos + 1..]));
                }
            } else {
                name.push(c);
            }
        }
        None
    } else if let Some(ch) = stop {
        let end = s.find(ch).unwrap_or(s.len());
        Some((s[..end].trim().to_string(), &s[end..]))
    } else {
        Some((s.trim().to_string(), ""))
    }
}

pub(crate) fn parse_acl_item(item: &str, whole: &str, role_oid: &dyn Fn(&str) -> Option<Oid>) -> Result<AclItem> {
    let lookup = |name: &str| -> Result<Oid> {
        role_oid(name)
            .ok_or_else(|| PgError::new(SqlState::INTERNAL_ERROR, format!("unknown role \"{name}\" in builtin acl")))
    };
    let (grantee_name, rest) = read_role_name(item, Some('=')).ok_or_else(|| malformed(whole))?;
    let rest = rest.trim_start().strip_prefix('=').ok_or_else(|| malformed(whole))?;
    let slash = rest.find('/').ok_or_else(|| malformed(whole))?;
    let (privs, grantor_part) = (&rest[..slash], &rest[slash + 1..]);
    let mut privileges = 0u32;
    let mut grant_options = 0u32;
    let mut last_bit = 0u32;
    for ch in privs.chars() {
        if ch.is_whitespace() {
            continue;
        }
        if ch == '*' {
            if last_bit == 0 {
                return Err(malformed(whole));
            }
            grant_options |= last_bit;
            continue;
        }
        match ACL_ALL_RIGHTS_STR.chars().position(|c| c == ch) {
            Some(p) => {
                last_bit = 1u32 << p;
                privileges |= last_bit;
            }
            None => {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid mode character: must be one of \"{ACL_ALL_RIGHTS_STR}\""),
                ))
            }
        }
    }
    let (grantor_name, _) = read_role_name(grantor_part, None).ok_or_else(|| malformed(whole))?;
    if grantor_name.is_empty() {
        return Err(malformed(whole));
    }
    let grantee = if grantee_name.is_empty() { 0 } else { lookup(&grantee_name)? };
    let grantor = lookup(&grantor_name)?;
    Ok(AclItem { grantee, grantor, privileges, grant_options })
}

/// Parse PG aclitem[] text (see module docs).
// CONTRACT
pub fn parse_acl_text(text: Option<&str>, role_oid: &dyn Fn(&str) -> Option<Oid>) -> Result<Option<Acl>> {
    let t = match text {
        Some(t) => t.trim(),
        None => return Ok(None),
    };
    if t.is_empty() {
        return Ok(None);
    }
    let inner = t.strip_prefix('{').and_then(|r| r.strip_suffix('}')).ok_or_else(|| malformed(t))?;
    let mut acl: Acl = Vec::new();
    for el in split_array_elements(inner, t)? {
        acl.push(parse_acl_item(&el, t, role_oid)?);
    }
    Ok(Some(acl))
}

#[cfg(test)]
#[path = "build_tests.rs"]
mod tests;
