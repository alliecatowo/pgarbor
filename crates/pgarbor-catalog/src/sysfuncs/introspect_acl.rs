use super::*;

// ---------------------------------------------------------------- ACLs

/// `pg_get_acl(classid, objid, objsubid)`: the ACL column of the object's catalog row; NULL for an
/// unpinned address, a missing object, or a catalog without ACLs.
pub(super) fn get_acl(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(class), Some(object)) = (oid_arg(args, 0), oid_arg(args, 1)) else {
        return Ok(Datum::Null);
    };
    let sub = args.get(2).and_then(Datum::as_i32).unwrap_or(0);
    if class == 0 || object == 0 {
        return Ok(Datum::Null);
    }
    let (relation, key, column) = match class {
        1259 if sub != 0 => (1249, "attrelid", "attacl"),
        1259 => (1259, "oid", "relacl"),
        1255 => (1255, "oid", "proacl"),
        1247 => (1247, "oid", "typacl"),
        2615 => (2615, "oid", "nspacl"),
        1262 => (1262, "oid", "datacl"),
        2612 => (2612, "oid", "lanacl"),
        // Large objects are addressed by the data catalog; their ACL is in the metadata one.
        2613 => (2995, "oid", "lomacl"),
        1213 => (1213, "oid", "spcacl"),
        2328 => (2328, "oid", "fdwacl"),
        1417 => (1417, "oid", "srvacl"),
        826 => (826, "oid", "defaclacl"),
        6243 => (6243, "oid", "paracl"),
        _ if crate::vrel::lookup(class).is_some() => return Ok(Datum::Null),
        _ => return Err(PgError::internal(format!("unrecognized class ID: {class}"))),
    };
    let Some(rel) = crate::vrel::lookup(relation) else {
        return Ok(Datum::Null);
    };
    let schema = rel.schema()?;
    let position = |name: &str| schema.columns.iter().position(|c| c.name == name);
    let (Some(key), Some(column), attnum) = (position(key), position(column), position("attnum")) else {
        return Err(PgError::internal(format!("catalog {relation} lacks its ACL columns")));
    };
    let scan = crate::vrel::ScanContext { env: ctx.env, session: ctx.session, io_config: ctx.io_config };
    let rows = crate::vrel::scan(&scan, relation, &crate::vrel::ScanRequest::all())?;
    let row = rows.iter().find(|row| {
        row.get(key).and_then(Datum::as_oid) == Some(object)
            && (relation != 1249 || attnum.and_then(|i| row.get(i)).and_then(Datum::as_i16).map(i32::from) == Some(sub))
    });
    Ok(row.and_then(|row| row.get(column).cloned()).unwrap_or(Datum::Null))
}

// ---------------------------------------------------------------- input validation

/// `Ok(None)` when `value` is valid input for the type, `Ok(Some(err))` with the input error otherwise.
/// Type-name errors and resource / internal / unsupported-feature errors are raised.
fn input_error(ctx: &CatalogCallCtx, value: &str, type_name: &str) -> Result<Option<PgError>> {
    let ty = names::parse_type_string(ctx.env, type_name)?;
    let mut io_ctx = IoCtx::new(ctx.env, ctx.io_config);
    io_ctx.now = ctx.session.transaction_timestamp();
    match io::input(&io_ctx, ty, value) {
        Ok(_) => Ok(None),
        Err(err) if (is_hard_error(&err) && !is_soft_tsquery_limit(ty, &err)) || is_hard_name_error(ty, &err) => Err(err),
        Err(err) if pgarbor_types::native_io::reports_hard(&err) => Err(err),
        Err(err) => Ok(Some(err)),
    }
}

fn is_hard_error(err: &PgError) -> bool {
    matches!(err.sqlstate.class(), "XX" | "53" | "54" | "57" | "58" | "0A")
}

/// `tsquery` input reports its operator-stack limit softly (PostgreSQL 18.7, `pushOpStack` with
/// `escontext`), although the class 54 limit would otherwise be hard.
fn is_soft_tsquery_limit(ty: pgarbor_types::TypeId, err: &PgError) -> bool {
    ty.oid == pgarbor_types::oids::TSQUERY
        && err.sqlstate == SqlState::PROGRAM_LIMIT_EXCEEDED
        && err.message == "tsquery is too complex"
}

/// PostgreSQL's `reg*` input functions report only some failures softly. The type-name grammar, type
/// modifiers and over-long qualified names raise even here; a blank or `SETOF` name is the soft one.
fn is_hard_name_error(ty: pgarbor_types::TypeId, err: &PgError) -> bool {
    use pgarbor_types::oids;
    let reads_names = matches!(
        ty.oid,
        oids::REGTYPE
            | oids::REGPROC
            | oids::REGPROCEDURE
            | oids::REGOPER
            | oids::REGOPERATOR
            | oids::REGCLASS
            | oids::REGCOLLATION
    );
    reads_names
        && (err.sqlstate == SqlState::SYNTAX_ERROR && !err.message.starts_with("invalid type name")
            || err.sqlstate == SqlState::INVALID_PARAMETER_VALUE)
}

pub(super) fn input_is_valid(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(value), Some(type_name)) = (text_arg(args, 0), text_arg(args, 1)) else {
        return Ok(Datum::Null);
    };
    Ok(Datum::Bool(input_error(ctx, value, type_name)?.is_none()))
}

pub(super) fn input_error_info(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(value), Some(type_name)) = (text_arg(args, 0), text_arg(args, 1)) else {
        return Ok(Datum::Null);
    };
    let fields = match input_error(ctx, value, type_name)? {
        None => vec![Datum::Null, Datum::Null, Datum::Null, Datum::Null],
        Some(err) => vec![
            Datum::Text(err.message.clone()),
            err.detail.clone().map_or(Datum::Null, Datum::Text),
            err.hint.clone().map_or(Datum::Null, Datum::Text),
            Datum::text(err.sqlstate.code()),
        ],
    };
    Ok(Datum::record(fields))
}

// ---------------------------------------------------------------- information_schema helpers

/// `_pg_truetypid(pg_attribute, pg_type)` / `_pg_truetypmod(...)`: base type and typmod of an attribute,
/// following domains through the type environment. The attribute row carries `atttypid` at position 2
/// and `atttypmod` at position 5 (pg_attribute column order); the type row is not needed because
/// `registry::base_type_and_typmod` follows domains itself. `None` for NULL input.
pub(super) fn true_type(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Option<(Oid, i32)>> {
    if args.iter().take(2).any(Datum::is_null) {
        return Ok(None);
    }
    let Some(Datum::Record(attr)) = args.first() else {
        return Err(PgError::internal("_pg_truetypid: first argument must be a pg_attribute row"));
    };
    let atttypid = attr
        .get(2)
        .and_then(Datum::as_oid)
        .ok_or_else(|| PgError::internal("_pg_truetypid: pg_attribute row lacks atttypid"))?;
    let atttypmod = attr
        .get(5)
        .and_then(Datum::as_i32)
        .ok_or_else(|| PgError::internal("_pg_truetypmod: pg_attribute row lacks atttypmod"))?;
    Ok(Some(registry::base_type_and_typmod(ctx.env, atttypid, atttypmod)))
}

// ---------------------------------------------------------------- set-returning helpers

/// `pg_get_keywords()`: one row per keyword, ordered by word, from the PG 18 keyword table.
pub(super) fn keyword_rows() -> Result<Vec<Datum>> {
    let mut keywords: Vec<(&str, u8, bool, &str)> = Vec::new();
    for line in KEYWORDS_CSV.lines().skip(1) {
        if line.is_empty() {
            continue;
        }
        let mut cols = line.splitn(4, ',');
        let (Some(word), Some(catcode), Some(barelabel), Some(catdesc)) =
            (cols.next(), cols.next(), cols.next(), cols.next())
        else {
            return Err(PgError::internal(format!("malformed pg_keywords row: {line}")));
        };
        let code = match catcode.as_bytes() {
            [c] => *c,
            _ => return Err(PgError::internal(format!("malformed pg_keywords category: {line}"))),
        };
        let bare = match barelabel {
            "t" => true,
            "f" => false,
            _ => return Err(PgError::internal(format!("malformed pg_keywords barelabel: {line}"))),
        };
        keywords.push((word, code, bare, catdesc));
    }
    keywords.sort_by(|a, b| a.0.cmp(b.0));
    Ok(keywords
        .into_iter()
        .map(|(word, code, bare, catdesc)| {
            let baredesc = if bare { "can be bare label" } else { "requires AS" };
            Datum::record(vec![
                Datum::text(word),
                Datum::Char(code),
                Datum::Bool(bare),
                Datum::text(catdesc),
                Datum::text(baredesc),
            ])
        })
        .collect())
}

/// One item as an `aclitem` value holds it, with its roles as OIDs.
fn aclitem_text(item: &AclItem) -> String {
    item.to_text(&|oid| format!("{ACL_ROLE_OID}{oid}"))
}

/// `makeaclitem(grantee, grantor, privileges, is_grantable)`; the list is comma separated and
/// case-insensitive (PG `convert_any_priv_string`).
pub(super) fn makeaclitem(_ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(grantee), Some(grantor), Some(list), Some(Datum::Bool(grantable))) =
        (oid_arg(args, 0), oid_arg(args, 1), text_arg(args, 2), args.get(3))
    else {
        return Ok(Datum::Null);
    };
    let mut privileges = 0u32;
    for chunk in list.split(',') {
        let word = chunk.trim_matches(|c: char| c.is_ascii_whitespace());
        let name = if word.eq_ignore_ascii_case("TEMPORARY") { "TEMP" } else { word };
        let Some(bit) = PRIV_NAMES.iter().position(|p| p.eq_ignore_ascii_case(name)) else {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("unrecognized privilege type: \"{word}\""),
            ));
        };
        privileges |= 1u32 << bit;
    }
    let grant_options = if *grantable { privileges } else { 0 };
    Ok(Datum::Text(aclitem_text(&AclItem { grantee, grantor, privileges, grant_options })))
}

/// `acldefault(objtype, owner)`: the built-in default ACL of an object kind.
pub(super) fn acldefault_fn(_ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(kind), Some(owner)) = (args.first().filter(|d| !d.is_null()), oid_arg(args, 1)) else {
        return Ok(Datum::Null);
    };
    let code = match kind {
        Datum::Text(s) => s.chars().next().unwrap_or('\0'),
        Datum::Char(c) => char::from(*c),
        other => return Err(PgError::internal(format!("acldefault: expected \"char\", got {}", other.variant_name()))),
    };
    let kind = match code {
        'c' => AclObject::Column,
        'r' => AclObject::Table,
        's' => AclObject::Sequence,
        'd' => AclObject::Database,
        'f' => AclObject::Function,
        'l' => AclObject::Language,
        'n' => AclObject::Schema,
        't' => AclObject::Tablespace,
        'L' => AclObject::LargeObject,
        'T' => AclObject::Type,
        'F' => AclObject::ForeignDataWrapper,
        'S' => AclObject::ForeignServer,
        'p' => AclObject::Parameter,
        other => return Err(PgError::internal(format!("unrecognized object type abbreviation: {other}"))),
    };
    let items = acldefault(kind, owner)?.iter().map(|i| Datum::Text(aclitem_text(i))).collect();
    Ok(Datum::array(crate::vrel::rowbuild::acl_vector(items)))
}

/// The items of an `aclitem[]` argument (PG `check_acl`); `None` for a NULL argument.
fn acl_arg(ctx: &CatalogCallCtx, args: &[Datum], i: usize) -> Result<Option<Vec<AclItem>>> {
    args.get(i).map_or(Ok(None), |d| acl_from_datum(ctx.env, d))
}

/// The items of an `aclitem[]` value; `None` for NULL.
pub(crate) fn acl_from_datum(env: &CatalogEnv, value: &Datum) -> Result<Option<Vec<AclItem>>> {
    let arr = match value {
        Datum::Null => return Ok(None),
        Datum::Array(arr) => arr,
        other => return Err(PgError::internal(format!("expected aclitem[], got {}", other.variant_name()))),
    };
    if arr.ndims() != 1 {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "ACL arrays must be one-dimensional"));
    }
    if arr.items.iter().any(Datum::is_null) {
        return Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "ACL arrays must not contain null values"));
    }
    arr.items.iter().map(|d| acl_item(env, d)).collect::<Result<Vec<_>>>().map(Some)
}

pub(super) fn acl_item_arg(ctx: &CatalogCallCtx, args: &[Datum], i: usize) -> Result<Option<AclItem>> {
    args.get(i).filter(|d| !d.is_null()).map(|d| acl_item(ctx.env, d)).transpose()
}

/// The item behind an `aclitem` value, which is kept in its output form.
fn acl_item(env: &CatalogEnv, d: &Datum) -> Result<AclItem> {
    let text =
        d.as_str().ok_or_else(|| PgError::internal(format!("expected aclitem, got {}", d.variant_name())))?;
    let role_oid = |name: &str| match name.strip_prefix(ACL_ROLE_OID) {
        Some(oid) => oid.parse().ok(),
        None => env.role_oid(name).ok(),
    };
    parse_acl_item(text, text, &role_oid)
}

/// `aclitem[] @> aclitem`: some item of the same grantee and grantor holds every privilege and grant option.
pub(super) fn aclcontains(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let (Some(acl), Some(wanted)) = (acl_arg(ctx, args, 0)?, acl_item_arg(ctx, args, 1)?) else {
        return Ok(Datum::Null);
    };
    Ok(Datum::Bool(acl.iter().any(|have| {
        have.grantee == wanted.grantee
            && have.grantor == wanted.grantor
            && have.privileges & wanted.privileges == wanted.privileges
            && have.grant_options & wanted.grant_options == wanted.grant_options
    })))
}

/// `hash_aclitem(aclitem)`: the low 32 bits of privileges (grant options in the high half) + grantee + grantor.
pub(super) fn hash_aclitem(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    Ok(acl_item_arg(ctx, args, 0)?.map_or(Datum::Null, |item| {
        Datum::Int4(item.privileges.wrapping_add(item.grantee).wrapping_add(item.grantor) as i32)
    }))
}

/// `hash_aclitem_extended(aclitem, seed)`: the sum of `hash_aclitem` widened to 64 bits; a zero seed
/// keeps the sum, any other seed hashes it (PG `hash_aclitem_extended`).
pub(super) fn hash_aclitem_extended(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let Some(item) = acl_item_arg(ctx, args, 0)? else { return Ok(Datum::Null) };
    let Some(seed) = args.get(1).and_then(|d| d.as_i64()) else { return Ok(Datum::Null) };
    let sum = item.privileges.wrapping_add(item.grantee).wrapping_add(item.grantor);
    let hash = if seed == 0 { u64::from(sum) } else { pgarbor_types::compare::pg_hash_uint32_extended(sum, seed as u64)? };
    Ok(Datum::Int8(hash as i64))
}

/// `aclexplode(aclitem[])`: one row (grantor, grantee, privilege_type, is_grantable) per privilege
/// bit of each item, items in array order and privileges in ascending acl bit (PG `aclexplode`).
pub(super) fn aclexplode_rows(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Vec<Datum>> {
    let mut rows = Vec::new();
    for item in acl_arg(ctx, args, 0)?.unwrap_or_default() {
        for (idx, name) in PRIV_NAMES.iter().enumerate() {
            let bit = 1u32 << idx;
            if item.privileges & bit != 0 {
                rows.push(Datum::record(vec![
                    Datum::Oid(item.grantor),
                    Datum::Oid(item.grantee),
                    Datum::text(*name),
                    Datum::Bool(item.grant_options & bit != 0),
                ]));
            }
        }
    }
    Ok(rows)
}

/// `pg_get_catalog_foreign_keys()`: one row per catalog foreign key, in the order of PG's table.
pub(super) fn catalog_fk_rows() -> Vec<Datum> {
    let text_array = |cols: &[&str]| Datum::array(Array::from_vec(25, cols.iter().map(|c| Datum::text(*c)).collect()));
    super::super::catalog_fk::CATALOG_FKS
        .iter()
        .map(|fk| {
            Datum::record(vec![
                Datum::Oid(fk.fk_table),
                text_array(fk.fk_cols),
                Datum::Oid(fk.pk_table),
                text_array(fk.pk_cols),
                Datum::Bool(fk.is_array),
                Datum::Bool(fk.is_opt),
            ])
        })
        .collect()
}

/// `pg_options_to_table(text[])`: `name=value` elements split at the first `=`; a missing value is NULL.
/// NULL elements are skipped (PG `untransformRelOptions`).
pub(super) fn publication_table_rows(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Vec<Datum>> {
    use crate::vrel::pg_publication::{filter_text, published_tables};
    let Some(Datum::Array(names)) = args.first() else { return Ok(Vec::new()) };
    let snap = ctx.env.snapshot();
    let publications = snap.publications();
    let mut wanted = Vec::with_capacity(names.items.len());
    for item in &names.items {
        let Datum::Text(name) = item else { continue };
        let found = publications.iter().find(|p| p.name == name.as_str()).copied().ok_or_else(|| {
            PgError::new(SqlState::UNDEFINED_OBJECT, format!("publication \"{name}\" does not exist"))
        })?;
        wanted.push(found);
    }
    Ok(published_tables(snap, &wanted)
        .into_iter()
        .map(|t| {
            let attnums = t.attnums();
            let attrs = if attnums.is_empty() { Datum::Null } else { crate::vrel::rowbuild::d::int2vector(&attnums) };
            Datum::record(vec![
                Datum::Oid(t.publication.oid),
                Datum::Oid(t.relation.oid),
                attrs,
                filter_text(ctx.env, t.member),
            ])
        })
        .collect())
}

pub(super) fn options_rows(args: &[Datum]) -> Result<Vec<Datum>> {
    let arr = match args.first() {
        None | Some(Datum::Null) => return Ok(Vec::new()),
        Some(Datum::Array(arr)) => arr,
        Some(other) => {
            return Err(PgError::internal(format!(
                "pg_options_to_table: expected text[], got {}",
                other.variant_name()
            )))
        }
    };
    let mut rows = Vec::with_capacity(arr.items.len());
    for item in &arr.items {
        let text = match item {
            Datum::Null => continue,
            Datum::Text(s) => s.as_str(),
            other => {
                return Err(PgError::internal(format!(
                    "pg_options_to_table: expected text elements, got {}",
                    other.variant_name()
                )))
            }
        };
        rows.push(match text.split_once('=') {
            Some((name, value)) => Datum::record(vec![Datum::text(name), Datum::text(value)]),
            None => Datum::record(vec![Datum::text(text), Datum::Null]),
        });
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::CatalogEnv;
    use crate::session::NullSessionInfo;
    use crate::testing;
    use pgarbor_types::catalog_data::PROCS;
    use pgarbor_types::{oids, Array, IoConfig};

    fn proc_named(name: &str) -> &'static BuiltinProc {
        PROCS.iter().find(|p| p.name == name).expect("proc is in PROCS")
    }

    fn call_named(env: &CatalogEnv, name: &str, args: &[Datum]) -> Result<Datum> {
        let io_config = IoConfig::default();
        let ctx = CatalogCallCtx { env, session: &NullSessionInfo, io_config: &io_config };
        call(&ctx, proc_named(name), args)
    }

    #[test]
    fn catalog_foreign_keys_keep_pg_order() {
        let rows = catalog_fk_rows();
        assert_eq!(rows.len(), 219);
        // PG: first pg_proc.pronamespace => pg_namespace.oid, last pg_subscription_rel.srrelid => pg_class.oid.
        let Datum::Record(first) = &rows[0] else { panic!("expected a record") };
        assert!(matches!(first[0], Datum::Oid(1255)));
        assert!(matches!(first[2], Datum::Oid(2615)));
        let Datum::Record(last) = &rows[218] else { panic!("expected a record") };
        assert!(matches!(last[0], Datum::Oid(6102)));
        assert!(matches!(last[2], Datum::Oid(1259)));
    }

    #[test]
    fn keywords_have_pg_categories_sorted() {
        let rows = keyword_rows().expect("keyword table parses");
        assert_eq!(rows.len(), 494);
        let decimal = rows
            .iter()
            .find(|r| matches!(r, Datum::Record(f) if matches!(&f[0], Datum::Text(w) if w == "decimal")))
            .expect("decimal is a keyword");
        assert!(matches!(decimal, Datum::Record(f) if matches!(
            &f[..],
            [_, Datum::Char(b'C'), Datum::Bool(true), Datum::Text(d), Datum::Text(b)]
                if d == "unreserved (cannot be function or type name)" && b == "can be bare label"
        )));
    }

    #[test]
    fn options_split_name_and_value() {
        let arr = Datum::Array(Box::new(Array::from_vec(25, vec![Datum::text("a=1"), Datum::text("b")])));
        let rows = options_rows(&[arr]).expect("text[] input");
        assert_eq!(rows.len(), 2);
        assert!(matches!(&rows[0], Datum::Record(f) if matches!(
            &f[..], [Datum::Text(n), Datum::Text(v)] if n == "a" && v == "1"
        )));
        assert!(matches!(&rows[1], Datum::Record(f) if matches!(
            &f[..], [Datum::Text(n), Datum::Null] if n == "b"
        )));
    }

    #[test]
    fn aclexplode_lists_each_privilege_with_grant_option() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let io_config = IoConfig::default();
        let ctx = CatalogCallCtx { env: &env, session: &NullSessionInfo, io_config: &io_config };
        let items = Datum::Array(Box::new(Array::from_vec(
            oids::ACLITEM,
            vec![Datum::text("=r*w/postgres")],
        )));
        let rows = call_set(&ctx, proc_named("aclexplode"), &[items])?;
        let bootstrap = 10;
        assert_eq!(rows.len(), 2);
        assert!(matches!(&rows[0], Datum::Record(f) if matches!(
            &f[..], [Datum::Oid(g), Datum::Oid(0), Datum::Text(p), Datum::Bool(true)]
                if *g == bootstrap && p == "SELECT"
        )));
        assert!(matches!(&rows[1], Datum::Record(f) if matches!(
            &f[..], [Datum::Oid(_), Datum::Oid(0), Datum::Text(p), Datum::Bool(false)] if p == "UPDATE"
        )));
        Ok(())
    }

    #[test]
    fn acl_containment_compares_grantor_and_grant_options() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let acl = |items: &[&str]| {
            Datum::array(Array::from_vec(oids::ACLITEM, items.iter().map(|i| Datum::text(*i)).collect()))
        };
        let holds = |item: &str| call_named(&env, "aclcontains", &[acl(&["=r*w/postgres"]), Datum::text(item)]);
        assert_eq!(holds("=r*/postgres")?, Datum::Bool(true));
        assert_eq!(holds("=w*/postgres")?, Datum::Bool(false));
        assert_eq!(holds(&format!("=r/{ACL_ROLE_OID}0"))?, Datum::Bool(false));
        let empty = call_named(&env, "aclcontains", &[acl(&[]), Datum::text("=r/postgres")]).unwrap_err();
        assert_eq!(empty.message, "ACL arrays must be one-dimensional");
        // PostgreSQL 18.6: hash_aclitem(makeaclitem(0, 10, 'SELECT,INSERT', true)) = 13
        assert_eq!(call_named(&env, "hash_aclitem", &[Datum::text("=a*r*/postgres")])?, Datum::Int4(13));
        // seed 0 keeps the 32-bit sum; other seeds hash it (hash_func: extended0 = standard).
        let item = Datum::text("=a*r*/postgres");
        assert_eq!(call_named(&env, "hash_aclitem_extended", &[item.clone(), Datum::Int8(0)])?, Datum::Int8(13));
        assert_ne!(call_named(&env, "hash_aclitem_extended", &[item, Datum::Int8(1)])?, Datum::Int8(13));
        Ok(())
    }

    #[test]
    fn filenodes_are_looked_up_in_their_tablespace() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let find = |ts: Oid, node: Oid| call_named(&env, "pg_filenode_relation", &[Datum::Oid(ts), Datum::Oid(node)]);
        assert_eq!(find(0, 2619)?, Datum::Oid(2619));
        assert_eq!(find(1664, 2619)?, Datum::Null);
        assert_eq!(find(1664, 1262)?, Datum::Oid(1262));
        assert_eq!(find(0, 1262)?, Datum::Null);
        assert_eq!(find(0, 0)?, Datum::Null);
        Ok(())
    }

    #[test]
    fn input_validity_and_error_info() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let valid = call_named(&env, "pg_input_is_valid", &[Datum::text("42"), Datum::text("int4")]);
        assert!(matches!(valid, Ok(Datum::Bool(true))));
        let invalid = call_named(&env, "pg_input_is_valid", &[Datum::text("abc"), Datum::text("int4")]);
        assert!(matches!(invalid, Ok(Datum::Bool(false))));
        match call_named(&env, "pg_input_error_info", &[Datum::text("abc"), Datum::text("int4")]) {
            Ok(Datum::Record(f)) => assert!(matches!(&f[3], Datum::Text(c) if c == "22P02")),
            _ => panic!("pg_input_error_info must return a record"),
        }
    }

    #[test]
    fn unknown_type_name_still_raises() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        match call_named(&env, "pg_input_is_valid", &[Datum::text("1"), Datum::text("nosuchtype")]) {
            Err(e) => assert_eq!(e.sqlstate.code(), "42704"),
            Ok(_) => panic!("unknown type must raise"),
        }
    }

    #[test]
    fn table_is_updatable_with_all_dml_bits() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let v = call_named(&env, "pg_relation_is_updatable", &[Datum::Oid(1259), Datum::Bool(true)]);
        assert!(matches!(v, Ok(Datum::Int4(28))));
    }

    #[test]
    fn tablespace_location_for_default_is_empty() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let v = call_named(&env, "pg_tablespace_location", &[Datum::Oid(0)]);
        assert!(matches!(v, Ok(Datum::Text(s)) if s.is_empty()));
    }
}

