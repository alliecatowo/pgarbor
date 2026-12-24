//! `search_path` parsing and resolution (PG `catalog/namespace.c` `recomputeNamespacePath`,
//! `utils/adt/varlena.c` `SplitIdentifierString`). Lease CAT-03.
//!
//! ## Parsing (`SearchPath::parse`)
//! The GUC value is a comma-separated identifier list (PG `SplitIdentifierString(value, ',')`):
//! - whitespace around items is ignored; unquoted items are DOWN-CASED (ASCII only, like PG's
//!   `downcase_identifier` for single-byte chars) and truncated to 63 bytes;
//! - `"Quoted"` items keep case; `""` inside quotes is a literal `"`; an empty quoted item `""`
//!   is a valid name that no schema has (it is skipped on resolution). `SET search_path TO ''`
//!   stores `""`, so this is what makes the empty path work;
//! - the item `$user` (unquoted or quoted `"$user"`) means the current user's same-named schema;
//! - empty string → empty list (valid: nothing in path, CREATE fails with 3F000
//!   `no schema has been selected to create in`);
//! - syntax errors (empty item like `a,,b`, unterminated quote, junk after a quoted item) →
//!   22023 `invalid value for parameter "search_path": "<value>"` + DETAIL `List syntax is invalid.`
//!   (`errors::invalid_search_path`).
//! Examples: `"$user", public` → [CurrentUser, Name("public")]; `A, "B"` → [Name("a"), Name("B")];
//! `pg_temp, public` → [Name("pg_temp"), Name("public")].
//!
//! ## Resolution (`resolve_search_path`)
//! Walk the items in order and build `explicit`:
//! - a schema on which the current user has no USAGE is skipped like a nonexistent one, so an
//!   unqualified name never finds an object in it (PG `preprocessNamespacePath`);
//! - `CurrentUser` → the schema named exactly like the current role, if it exists;
//! - `Name("pg_temp")` → the session temp schema if one exists (`temp_namespace`), else skipped
//!   (PG would create it lazily on first temp object; later work);
//! - `Name(n)` → the schema `n` if it exists; nonexistent schemas are silently skipped;
//! - duplicates are skipped (first occurrence wins).
//! The implicit `pg_catalog` and temp schema below are searched without a privilege check.
//! `creation_namespace` = the first element of `explicit` (PG `firstNS = linitial(oidlist)`). It CAN
//! be pg_catalog when listed first; creating there then fails with 42501
//! `permission denied to create "pg_catalog.x"`. If `pg_temp` is first, the temp schema is the creation
//! namespace. None if `explicit` is empty.
//! `effective` = `explicit` with implicit additions in front: if `pg_catalog` is not in `explicit`
//! it is prepended; if a temp schema exists and is not in `explicit`, it is prepended before that
//! (`effective_for_relations`: relations and type names search it; operators never do, PG
//! `OpernameGetOprid`; `activeTempCreationPending` rules).
//! `current_schemas(false)` = `explicit` names; `current_schemas(true)` = `effective` names
//! (PG 18: `SELECT current_schemas(true)` with default path → `{pg_catalog,public}`).
use crate::acl::SchemaRights;
use crate::builtin::PG_CATALOG_NAMESPACE;
use crate::errors;
use crate::model::acl_mode;
use crate::snapshot::CatalogSnapshot;
use pgarbor_common::{Oid, Result};

/// PG `NAMEDATALEN - 1`: identifiers in `search_path` are truncated to this many bytes.
const MAX_IDENT_BYTES: usize = 63;
/// The special `$user` item.
const CURRENT_USER_ITEM: &str = "$user";
/// The special `pg_temp` item (the session's temp schema).
const TEMP_ITEM: &str = "pg_temp";

/// One parsed search_path element.
// CONTRACT
/// First OID of the range reserved for per-session temporary namespaces. The namespace of session
/// number `n` has a fixed OID, so names resolve to it before the first temporary object creates it.
pub const TEMP_NAMESPACE_BASE: Oid = 0x8000_0000;

/// OID of the temporary namespace of the session with `ProcNumber` `number`.
pub fn temp_namespace_oid(number: i32) -> Oid {
    TEMP_NAMESPACE_BASE.wrapping_add(number.unsigned_abs())
}

/// The name of the temporary schema `ns`.
pub(crate) fn temp_namespace_name(ns: Oid) -> String {
    format!("pg_temp_{}", ns.wrapping_sub(TEMP_NAMESPACE_BASE))
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SearchPathItem {
    /// `$user`
    CurrentUser,
    /// A schema name (already case-folded / unquoted).
    Name(String),
}

/// A parsed `search_path` setting.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SearchPath {
    pub items: Vec<SearchPathItem>,
}

impl Default for SearchPath {
    /// PG default `"$user", public`.
    fn default() -> SearchPath {
        SearchPath { items: vec![SearchPathItem::CurrentUser, SearchPathItem::Name("public".into())] }
    }
}

impl SearchPath {
    /// The PG default GUC text.
    pub const DEFAULT_TEXT: &'static str = "\"$user\", public";

    /// Parse the GUC value (see module docs).
    // CONTRACT
    pub fn parse(value: &str) -> Result<SearchPath> {
        match split_identifiers(value) {
            Some(items) => Ok(SearchPath { items }),
            None => Err(errors::invalid_search_path(value)),
        }
    }
}

/// Whitespace as PG's `scanner_isspace`: space, tab, newline, carriage return, vertical tab, form feed.
fn is_list_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// Index of the first non-whitespace byte at or after `i` (`bytes.len()` if none).
fn skip_space(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && is_list_space(bytes[i]) {
        i += 1;
    }
    i
}

/// PG `SplitIdentifierString(value, ',')` plus `$user` recognition. Returns `None` on any syntax
/// error (the caller reports 22023). An empty or all-whitespace value is an empty list.
fn split_identifiers(value: &str) -> Option<Vec<SearchPathItem>> {
    Some(split_identifier_string(value)?.into_iter().map(classify).collect())
}

/// PG `SplitIdentifierString(value, ',')`: the names of a list setting, `None` on a syntax error.
pub fn split_identifier_string(value: &str) -> Option<Vec<String>> {
    let bytes = value.as_bytes();
    // A NUL byte cannot appear in a GUC value (PG C strings end there); reject it as bad syntax.
    if bytes.contains(&0) {
        return None;
    }
    let n = bytes.len();
    let mut items = Vec::new();
    let mut i = skip_space(bytes, 0);
    if i == n {
        return Some(items);
    }
    loop {
        // An item is required here: the value starts with one, or a comma was just consumed.
        if i >= n {
            return None;
        }
        let name = if bytes[i] == b'"' {
            let (name, next) = quoted_identifier(value, i)?;
            i = next;
            name
        } else {
            // Unquoted: runs to a separator or whitespace; folded to ASCII lower case.
            let start = i;
            while i < n && bytes[i] != b',' && !is_list_space(bytes[i]) {
                i += 1;
            }
            if i == start {
                return None;
            }
            value[start..i].to_ascii_lowercase()
        };
        items.push(truncate_ident(name));
        i = skip_space(bytes, i);
        if i == n {
            return Some(items);
        }
        if bytes[i] != b',' {
            return None;
        }
        i = skip_space(bytes, i + 1);
    }
}

/// Parse a double-quoted identifier whose opening quote is at byte `start`. Returns the name (case
/// kept, `""` collapsed to `"`) and the byte index just past the closing quote. An empty name is
/// allowed (PG `SplitIdentifierString`); an unterminated quote is invalid.
fn quoted_identifier(value: &str, start: usize) -> Option<(String, usize)> {
    let bytes = value.as_bytes();
    let n = bytes.len();
    let mut name = String::new();
    // `seg` is the start of the not-yet-copied run; all indices sit next to ASCII quotes, so they
    // are char boundaries and the slices below cannot split a UTF-8 sequence.
    let mut seg = start + 1;
    let mut j = start + 1;
    loop {
        if j >= n {
            return None;
        }
        if bytes[j] == b'"' {
            name.push_str(&value[seg..j]);
            if j + 1 < n && bytes[j + 1] == b'"' {
                name.push('"');
                j += 2;
                seg = j;
            } else {
                break;
            }
        } else {
            j += 1;
        }
    }
    Some((name, j + 1))
}

/// Truncate to `MAX_IDENT_BYTES` bytes on a character boundary (PG `pg_mbcliplen`).
fn truncate_ident(mut name: String) -> String {
    if name.len() > MAX_IDENT_BYTES {
        let mut cut = MAX_IDENT_BYTES;
        while !name.is_char_boundary(cut) {
            cut -= 1;
        }
        name.truncate(cut);
    }
    name
}

/// `$user` (unquoted or quoted) is the current-user item; everything else is a name.
fn classify(name: String) -> SearchPathItem {
    if name == CURRENT_USER_ITEM {
        SearchPathItem::CurrentUser
    } else {
        SearchPathItem::Name(name)
    }
}

/// A search path resolved against one snapshot and role.
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedSearchPath {
    /// Existing schemas named by the setting, in order, deduplicated.
    pub explicit: Vec<Oid>,
    /// Search order for types, functions, operators, collations (implicit pg_catalog included).
    pub effective: Vec<Oid>,
    /// Search order for relations (temp schema first when it exists, then `effective`).
    pub effective_for_relations: Vec<Oid>,
    /// Where unqualified CREATE puts objects.
    pub creation_namespace: Option<Oid>,
    /// The session's temp schema, if any.
    pub temp_namespace: Option<Oid>,
}

impl ResolvedSearchPath {
    /// Builtin-only path used before a session exists: [pg_catalog, public].
    pub fn builtin_default() -> ResolvedSearchPath {
        ResolvedSearchPath {
            explicit: vec![crate::builtin::PUBLIC_NAMESPACE],
            effective: vec![crate::builtin::PG_CATALOG_NAMESPACE, crate::builtin::PUBLIC_NAMESPACE],
            effective_for_relations: vec![crate::builtin::PG_CATALOG_NAMESPACE, crate::builtin::PUBLIC_NAMESPACE],
            creation_namespace: Some(crate::builtin::PUBLIC_NAMESPACE),
            temp_namespace: None,
        }
    }
    /// Position of `ns` in `effective` (used as `FuncCandidate::path_pos`), None if not searched.
    /// Search order for functions and operators: PG never looks them up in the temporary
    /// namespace unless the call is schema-qualified (`FuncnameGetCandidates`).
    pub fn routine_path(&self) -> impl Iterator<Item = Oid> + '_ {
        self.effective.iter().copied().filter(|ns| Some(*ns) != self.temp_namespace)
    }

    pub fn position(&self, ns: Oid) -> Option<u32> {
        self.effective.iter().position(|n| *n == ns).map(|p| p as u32)
    }
}

/// Resolve `path` for `current_user` connected to `database` (see module docs).
// CONTRACT
pub fn resolve_search_path(
    snapshot: &CatalogSnapshot,
    path: &SearchPath,
    current_user: Oid,
    database: Oid,
    temp_namespace: Option<Oid>,
) -> ResolvedSearchPath {
    let rights = SchemaRights::new(snapshot, database, current_user);
    let usable = |name: &str| {
        snapshot
            .namespace_by_name(name)
            .filter(|ns| Some(ns.oid) == temp_namespace || rights.allow(ns, acl_mode::USAGE))
            .map(|ns| ns.oid)
    };
    // explicit: items in order; missing and forbidden schemas skipped; duplicates dropped (first wins).
    let mut explicit: Vec<Oid> = Vec::with_capacity(path.items.len());
    for item in &path.items {
        let found: Option<Oid> = match item {
            SearchPathItem::CurrentUser => snapshot.role_name(current_user).and_then(usable),
            SearchPathItem::Name(name) if name == TEMP_ITEM => temp_namespace,
            SearchPathItem::Name(name) => usable(name),
        };
        if let Some(oid) = found {
            if !explicit.contains(&oid) {
                explicit.push(oid);
            }
        }
    }

    // effective: pg_catalog is implicitly searched first unless listed explicitly.
    let mut effective: Vec<Oid> = Vec::with_capacity(explicit.len() + 1);
    if !explicit.contains(&PG_CATALOG_NAMESPACE) {
        effective.push(PG_CATALOG_NAMESPACE);
    }
    effective.extend_from_slice(&explicit);

    // effective_for_relations: the temp schema is searched first for relations when it exists and
    // was not listed explicitly (PG `activeTempCreationPending` rules); otherwise identical.
    let mut effective_for_relations: Vec<Oid> = Vec::with_capacity(effective.len() + 1);
    if let Some(temp) = temp_namespace {
        if !explicit.contains(&temp) {
            effective_for_relations.push(temp);
        }
    }
    effective_for_relations.extend_from_slice(&effective);

    // PG `firstNS = linitial(oidlist)`: the first explicit schema, which may be pg_catalog.
    let creation_namespace = explicit.first().copied();

    ResolvedSearchPath { explicit, effective, effective_for_relations, creation_namespace, temp_namespace }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin::{BOOTSTRAP_SUPERUSER, POSTGRES_DATABASE};
    use crate::ddl::spec::CreateRoleSpec;
    use crate::model::{DropBehavior, ObjClass, ObjectAddress};
    use crate::{testing, CatalogEnv};

    fn items(value: &str) -> Vec<SearchPathItem> {
        SearchPath::parse(value).expect("valid search_path").items
    }

    fn name(s: &str) -> SearchPathItem {
        SearchPathItem::Name(s.to_string())
    }

    /// `path` as the bootstrap superuser.
    fn resolve(env: &CatalogEnv, path: &SearchPath, temp: Option<Oid>) -> ResolvedSearchPath {
        resolve_search_path(env.snapshot(), path, BOOTSTRAP_SUPERUSER, POSTGRES_DATABASE, temp)
    }

    #[test]
    fn default_text_parses_to_default() {
        assert_eq!(SearchPath::parse(SearchPath::DEFAULT_TEXT).expect("default"), SearchPath::default());
        assert_eq!(SearchPath::parse("\"$user\", public").expect("default"), SearchPath::default());
    }

    #[test]
    fn unquoted_names_fold_and_quoted_keep_case() {
        assert_eq!(items("A, \"B\""), vec![name("a"), name("B")]);
        assert_eq!(items("  Public  ,\tMixed_Case  "), vec![name("public"), name("mixed_case")]);
        assert_eq!(items(r#""a""b""#), vec![name("a\"b")]);
        assert_eq!(items(r#""x y", z"#), vec![name("x y"), name("z")]);
    }

    #[test]
    fn current_user_item_forms() {
        assert_eq!(items("$user"), vec![SearchPathItem::CurrentUser]);
        assert_eq!(items("\"$user\""), vec![SearchPathItem::CurrentUser]);
        // Quoted names do not fold case, so this is a plain schema name.
        assert_eq!(items("\"$USER\""), vec![name("$USER")]);
    }

    #[test]
    fn a_quoted_empty_name_is_one_item() {
        assert_eq!(items("\"\""), vec![name("")]);
        assert_eq!(items("a, \"\""), vec![name("a"), name("")]);
    }

    #[test]
    fn empty_and_blank_values_are_empty_lists() {
        assert!(items("").is_empty());
        assert!(items("   \t ").is_empty());
    }

    #[test]
    fn empty_quoted_item_is_a_name_no_schema_has() {
        assert_eq!(items("\"\""), vec![name("")]);
        assert_eq!(items("public, \"\""), vec![name("public"), name("")]);
    }

    #[test]
    fn syntax_errors_are_rejected() {
        for bad in ["a,,b", "a,", ",a", "\"abc", "\"a\"b", "a b", "a\0b", "\"a\"\"", ","] {
            assert!(SearchPath::parse(bad).is_err(), "expected syntax error for {bad:?}");
        }
    }

    #[test]
    fn identifiers_truncate_to_63_bytes() {
        let long = "a".repeat(70);
        assert_eq!(items(&long), vec![name(&"a".repeat(63))]);
        // 40 two-byte chars = 80 bytes; cut lands on a boundary at 62 bytes (31 chars).
        let multi = "é".repeat(40);
        assert_eq!(items(&multi), vec![name(&"é".repeat(31))]);
    }

    #[test]
    fn resolve_default_path_on_bootstrapped_snapshot() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let r = resolve(&env, &SearchPath::default(), None);
        // `$user` names no schema for role postgres, so only public remains.
        assert_eq!(r.explicit, vec![2200]);
        assert_eq!(r.effective, vec![PG_CATALOG_NAMESPACE, 2200]);
        assert_eq!(r.effective_for_relations, vec![PG_CATALOG_NAMESPACE, 2200]);
        assert_eq!(r.creation_namespace, Some(2200));
        assert_eq!(r.temp_namespace, None);
    }

    #[test]
    fn current_user_maps_to_same_named_schema() {
        let (mut kv, env) = testing::bootstrapped().expect("bootstrap");
        let own = SearchPath::parse("$user").expect("p");
        assert!(resolve(&env, &own, None).explicit.is_empty());
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_schema("postgres", 10, false).map(|_| ())).expect("create schema");
        let ns = env.namespace_oid("postgres").expect("schema");
        assert_eq!(resolve(&env, &own, None).explicit, vec![ns]);
    }

    #[test]
    fn schemas_without_usage_are_skipped() {
        let (mut kv, env) = testing::bootstrapped().expect("bootstrap");
        let mut ids = (0, 0, 0);
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let user = t.create_role(&CreateRoleSpec::new("u"))?;
            let hidden = t.create_schema("hidden", BOOTSTRAP_SUPERUSER, false)?;
            let own = t.create_schema("u", user, false)?;
            ids = (user, hidden.unwrap_or(0), own.unwrap_or(0));
            Ok(())
        })
        .expect("setup");
        let (user, hidden, own) = ids;
        let path = SearchPath::parse("hidden, $user, public").expect("p");
        assert_eq!(resolve(&env, &path, None).explicit, vec![hidden, 2200]);
        let r = resolve_search_path(env.snapshot(), &path, user, POSTGRES_DATABASE, None);
        assert_eq!(r.explicit, vec![own, 2200]);
        assert_eq!(r.effective, vec![PG_CATALOG_NAMESPACE, own, 2200]);
        assert_eq!(r.creation_namespace, Some(own));
        // The session may always use its own temporary schema.
        let r = resolve_search_path(env.snapshot(), &path, user, POSTGRES_DATABASE, Some(hidden));
        assert_eq!(r.explicit, vec![hidden, own, 2200]);
        // An environment follows its user and its catalog.
        let env = env.with_current_user(user, &path).expect("env");
        assert_eq!(env.path().explicit, vec![own, 2200]);
        let (_, env) = testing::run(&mut kv, &env.with_current_user(BOOTSTRAP_SUPERUSER, &path).expect("env"), |t| {
            t.drop_objects(&[ObjectAddress::new(ObjClass::Namespace, hidden)], DropBehavior::Restrict)
        })
        .expect("drop");
        assert_eq!(env.path().explicit, vec![2200]);
    }

    #[test]
    fn empty_path_has_no_creation_namespace() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let r = resolve(&env, &SearchPath::parse("").expect("p"), None);
        assert!(r.explicit.is_empty());
        assert_eq!(r.effective, vec![PG_CATALOG_NAMESPACE]);
        assert_eq!(r.creation_namespace, None);
    }

    #[test]
    fn missing_and_duplicate_schemas_are_dropped() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let p = SearchPath::parse("nope, public, public, pg_catalog, missing").expect("p");
        let r = resolve(&env, &p, None);
        assert_eq!(r.explicit, vec![2200, PG_CATALOG_NAMESPACE]);
        // pg_catalog is listed, so it is not prepended again.
        assert_eq!(r.effective, vec![2200, PG_CATALOG_NAMESPACE]);
        assert_eq!(r.creation_namespace, Some(2200));
    }

    #[test]
    fn pg_catalog_first_is_creation_namespace() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let p = SearchPath::parse("pg_catalog, public").expect("p");
        let r = resolve(&env, &p, None);
        assert_eq!(r.creation_namespace, Some(PG_CATALOG_NAMESPACE));
        assert_eq!(r.effective, vec![PG_CATALOG_NAMESPACE, 2200]);
    }

    #[test]
    fn pg_temp_uses_temp_namespace_when_present() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let temp: Oid = 9999;

        // Listed first: temp is the creation namespace and is not added again for relations.
        let p = SearchPath::parse("pg_temp, public").expect("p");
        let r = resolve(&env, &p, Some(temp));
        assert_eq!(r.explicit, vec![temp, 2200]);
        assert_eq!(r.creation_namespace, Some(temp));
        assert_eq!(r.effective, vec![PG_CATALOG_NAMESPACE, temp, 2200]);
        assert_eq!(r.effective_for_relations, vec![PG_CATALOG_NAMESPACE, temp, 2200]);
        assert_eq!(r.temp_namespace, Some(temp));

        // Not listed: temp is searched first for relations only.
        let p = SearchPath::parse("public").expect("p");
        let r = resolve(&env, &p, Some(temp));
        assert_eq!(r.explicit, vec![2200]);
        assert_eq!(r.effective, vec![PG_CATALOG_NAMESPACE, 2200]);
        assert_eq!(r.effective_for_relations, vec![temp, PG_CATALOG_NAMESPACE, 2200]);
        assert_eq!(r.creation_namespace, Some(2200));
    }

    #[test]
    fn pg_temp_skipped_when_no_temp_schema() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let p = SearchPath::parse("pg_temp, public").expect("p");
        let r = resolve(&env, &p, None);
        assert_eq!(r.explicit, vec![2200]);
        assert_eq!(r.creation_namespace, Some(2200));
        assert_eq!(r.temp_namespace, None);
    }
}
