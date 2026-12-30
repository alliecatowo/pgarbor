//! information_schema, part 2 (columns and types): `columns`, `element_types`, `domains`,
//! `domain_constraints`, `column_domain_usage`, `column_udt_usage`, `domain_udt_usage`,
//! `column_column_usage`. Lease CAT-41. Authoritative semantics: the CREATE VIEW of each name in
//! PG 18.6 `src/backend/catalog/information_schema.sql`; visibility, domain/Datum conventions and the
//! `RoleGraph` privilege test: see `is_core.rs`.
//!
//! ## Shared helper [`describe_type_for_info_schema`]
//! Everything that prints a column/parameter/attribute type uses the same derivation (PG's
//! `_pg_char_max_length`, `_pg_char_octet_length`, `_pg_numeric_precision(_radix)`,
//! `_pg_numeric_scale`, `_pg_datetime_precision`, `_pg_interval_type`, `_pg_truetypid/_pg_truetypmod`,
//! and the `data_type`/`udt_*` CASE expressions). Oracle examples (PG 18.6, `information_schema.columns`):
//! | declared type | data_type | char_max_len | char_octet_len | num_prec | radix | scale | udt_name |
//! |---|---|---|---|---|---|---|---|
//! | `int` | integer | | | 32 | 2 | 0 | int4 |
//! | `varchar(10)` | character varying | 10 | 40 | | | | varchar |
//! | `text` | text | | 1073741824 | | | | text |
//! | `numeric(10,2)` | numeric | | | 10 | 10 | 2 | numeric |
//! | `int[]` | ARRAY | | | | | | _int4 |
//! | enum `mood` | USER-DEFINED | | | | | | mood (udt_schema = enum's schema) |
//! | domain `pos` over int | integer (the BASE type) | | | 32 | 2 | 0 | int4 (+ domain_catalog/schema/name filled) |
//! | `timestamp(3)` | timestamp without time zone | | | | | | datetime_precision 3 |
//! `udt_schema` is the type's schema (`pg_catalog` for builtins); `udt_catalog` the database. Octet
//! length is `4 * n` for UTF8 `varchar(n)`/`char(n)` and 1073741824 for unbounded text. Typmod decoding
//! lives in `pgarbor_types::typmod`. `collation_name` is filled ONLY when the column's collation
//! differs from its type's default collation (`NULL` for default text columns - oracle).
//!
//! ## Relations
//! - **columns**: one row per non-dropped, non-system column of tables/views/matviews?/composite? -
//!   PG: relkind IN ('r','v','f','p') (NOT matviews, NOT composite), visible per `is_core.rs`,
//!   `attnum > 0`. Oracle for `create table t(id serial ..., a varchar(10) not null default 'x', ...)`:
//!   `ordinal_position` = attnum (dropped columns leave gaps), `column_default` = the default text
//!   (`nextval('t_id_seq'::regclass)`, `'x'::character varying`) - NULL for generated columns,
//!   `is_nullable` `NO`/`YES` from `not_null`, `dtd_identifier` = attnum as text,
//!   `is_self_referencing` `NO`, `is_identity` `YES`/`NO` with `identity_generation`
//!   (`ALWAYS`/`BY DEFAULT`), `identity_start/increment/maximum/minimum` (text of the identity sequence
//!   values) and `identity_cycle` `YES`/`NO` (NO for non-identity), `is_generated` `ALWAYS`/`NEVER`,
//!   `generation_expression` (the generation expression text, e.g. `((a)::text || 'y'::text)`),
//!   `is_updatable` `YES` for base-table columns (views: per `view_updatable_events`).
//!   `scope_*`, `maximum_cardinality`, `character_set_*` NULL (`character_set_name` is set for
//!   character types in PG: `character_set_catalog/schema` NULL, `character_set_name` = `UTF8`).
//! - **element_types**: one row per array-typed column/parameter/attribute: `object_catalog,
//!   object_schema, object_name, object_type` (`TABLE`, `USER-DEFINED TYPE`, `ROUTINE`, ...),
//!   `collection_type_identifier` (= `dtd_identifier`), `data_type` of the ELEMENT (+ the same
//!   detail columns), `udt_*` of the element, `dtd_identifier` = `a`-style as PG prints.
//! - **domains**: `domain_catalog/schema/name, data_type` (base type) + type-detail columns,
//!   `domain_default` (default text), `udt_*` of the base type, `dtd_identifier` `1`. Visible by
//!   `pg_has_role(typowner, 'USAGE') OR has_type_privilege(oid, 'USAGE')`.
//! - **domain_constraints**: every `Constraint` with `domain != 0`: `constraint_catalog/schema/name,
//!   domain_catalog/schema/name, is_deferrable` `NO`, `initially_deferred` `NO` (includes PG 18
//!   `NOT NULL` domain constraints).
//! - **column_domain_usage**: columns whose declared type is a domain: `domain_catalog/schema/name,
//!   table_catalog/schema/name, column_name`.
//! - **column_udt_usage**: every column of tables/views with its `udt_catalog/schema/name` (base type
//!   name for domains): oracle shows `int4`, `text`, ... for all columns.
//! - **domain_udt_usage**: `udt_catalog/schema/name` of each domain's base type + domain identity.
//! - **column_column_usage**: for each generated column, one row per column its expression depends
//!   on: `table_catalog/schema/name, column_name, dependent_column` (from `Column::default.expr.depends_on`
//!   column addresses of the same table).
//!
//! ## Implementation notes (PG 18.6 divergences and assumptions)
//! - `character_set_name` is NULL: the 18.6 `columns` view says `CAST(null AS sql_identifier)`.
//! - System relations (OID < 16384) with no stored ACL are treated as `SELECT`-able by PUBLIC (initdb
//!   grants `=r/postgres` on every system relation; the builtin `Relation`s carry no ACL).
//! - `is_updatable` is `YES` for tables and auto-updatable view columns.
//! - Builtin types are owned by the bootstrap superuser, which matters for the views that test
//!   `pg_has_role(typowner, 'USAGE')` only (`column_udt_usage`, `domain_udt_usage`, ...).
use crate::printer::TextOwner;
use super::rowbuild::{d, RowBuilder};
use super::{define_vrel, Row, ScanContext, ScanRequest, VirtualRelation};
use crate::acl::{self, AclObject, RoleGraph};
use crate::builtin::{self, relid, BOOTSTRAP_SUPERUSER};
use crate::env::CatalogEnv;
use crate::model::{
    acl_mode, Acl, Column, FuncKind, IdentityKind, ObjClass, RelKind, Relation, StoredExpr, TypeDef, TypeObj,
};
use crate::snapshot::{CatalogSnapshot, UserTypeRef};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::catalog_data::{self, ProcKind};
use pgarbor_types::typmod as pgtypmod;
use pgarbor_types::{names, oids, registry, Datum, TypeEnv};
use std::collections::HashMap;

/// Type-derived columns shared by columns/attributes/parameters/domains/element_types
/// (module docs table). `None` = SQL NULL.
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InfoSchemaType {
    pub data_type: String,
    pub character_maximum_length: Option<i32>,
    pub character_octet_length: Option<i32>,
    pub numeric_precision: Option<i32>,
    pub numeric_precision_radix: Option<i32>,
    pub numeric_scale: Option<i32>,
    pub datetime_precision: Option<i32>,
    pub interval_type: Option<String>,
    pub interval_precision: Option<i32>,
    /// Schema and name of the (base) UDT: `pg_catalog`/`int4`.
    pub udt_schema: String,
    pub udt_name: String,
    /// Set when the declared type is a domain.
    pub domain_schema: Option<String>,
    pub domain_name: Option<String>,
    /// Element type description for arrays (`data_type == "ARRAY"`).
    pub element: Option<Box<InfoSchemaType>>,
}

/// PG `pg_encoding_max_length` for the encodings a database can have.
fn encoding_max_length(encoding: i32) -> i32 {
    match encoding {
        // SQL_ASCII
        0 => 1,
        // EUC_JP, EUC_CN, EUC_KR, JOHAB
        1 | 2 | 3 | 5 => 3,
        // LATIN*, ISO_8859_*, WIN*, KOI8*
        8..=29 => 1,
        // UTF8, EUC_TW, MULE_INTERNAL, GB18030, ...
        _ => 4,
    }
}

/// `_pg_char_max_length`.
fn pg_char_max_length(type_oid: Oid, typmod: i32) -> Option<i32> {
    if typmod == -1 {
        return None;
    }
    match type_oid {
        oids::BPCHAR | oids::VARCHAR => Some(typmod - 4),
        oids::BIT | oids::VARBIT => Some(typmod),
        _ => None,
    }
}

/// `_pg_char_octet_length`.
fn pg_char_octet_length(type_oid: Oid, typmod: i32, enc_max: i32) -> Option<i32> {
    match type_oid {
        oids::TEXT | oids::BPCHAR | oids::VARCHAR => {
            if typmod == -1 {
                Some(1 << 30)
            } else {
                pg_char_max_length(type_oid, typmod).map(|n| n.saturating_mul(enc_max))
            }
        }
        _ => None,
    }
}

/// `_pg_numeric_precision`.
fn pg_numeric_precision(type_oid: Oid, typmod: i32) -> Option<i32> {
    match type_oid {
        oids::INT2 => Some(16),
        oids::INT4 => Some(32),
        oids::INT8 => Some(64),
        oids::NUMERIC => {
            if typmod == -1 {
                None
            } else {
                Some(((typmod - 4) >> 16) & 0xFFFF)
            }
        }
        oids::FLOAT4 => Some(24),
        oids::FLOAT8 => Some(53),
        _ => None,
    }
}

/// `_pg_numeric_precision_radix`.
fn pg_numeric_precision_radix(type_oid: Oid) -> Option<i32> {
    match type_oid {
        oids::INT2 | oids::INT4 | oids::INT8 | oids::FLOAT4 | oids::FLOAT8 => Some(2),
        oids::NUMERIC => Some(10),
        _ => None,
    }
}

/// `_pg_numeric_scale`.
fn pg_numeric_scale(type_oid: Oid, typmod: i32) -> Option<i32> {
    match type_oid {
        oids::INT2 | oids::INT4 | oids::INT8 => Some(0),
        oids::NUMERIC => {
            if typmod == -1 {
                None
            } else {
                Some((typmod - 4) & 0xFFFF)
            }
        }
        _ => None,
    }
}

/// `_pg_datetime_precision`.
fn pg_datetime_precision(type_oid: Oid, typmod: i32) -> Option<i32> {
    match type_oid {
        oids::DATE => Some(0),
        oids::TIME | oids::TIMESTAMP | oids::TIMESTAMPTZ | oids::TIMETZ => Some(if typmod < 0 { 6 } else { typmod }),
        oids::INTERVAL => Some(if typmod < 0 || typmod & 0xFFFF == 0xFFFF { 6 } else { typmod & 0xFFFF }),
        _ => None,
    }
}

/// `_pg_interval_type`: `upper(substring(format_type(interval, typmod) similar 'interval[()0-9]* #"%#"'
/// escape '#'))`, i.e. the text after `interval`, any `(`/`)`/digits and one space; NULL when the
/// type output has no field list.
fn pg_interval_type(type_oid: Oid, typmod: i32) -> Result<Option<String>> {
    if type_oid != oids::INTERVAL {
        return Ok(None);
    }
    let suffix = pgtypmod::typmod_out(oids::INTERVAL, typmod)?;
    let rest = suffix.trim_start_matches(|c: char| c == '(' || c == ')' || c.is_ascii_digit());
    Ok(rest.strip_prefix(' ').map(|r| r.to_uppercase()))
}

fn namespace_name(snap: &CatalogSnapshot, oid: Oid) -> Result<&str> {
    snap.namespace(oid)
        .map(|n| n.name.as_str())
        .ok_or_else(|| PgError::internal(format!("cache lookup failed for namespace {oid}")))
}

/// `data_type` of a type with PG's `CASE` (ARRAY / pg_catalog name / USER-DEFINED).
fn data_type_text(env: &CatalogEnv, oid: Oid, info: &registry::TypeInfo) -> Result<String> {
    if info.elem != 0 && info.len == -1 {
        Ok("ARRAY".to_string())
    } else if info.namespace == oids::PG_CATALOG_NAMESPACE {
        Ok(names::display_name(env, oid))
    } else {
        Ok("USER-DEFINED".to_string())
    }
}

/// Derive [`InfoSchemaType`] for `(type_oid, typmod)` (module docs). Unknown type -> XX000
/// `cache lookup failed for type <oid>`.
// CONTRACT
pub fn describe_type_for_info_schema(env: &CatalogEnv, type_oid: Oid, typmod: i32) -> Result<InfoSchemaType> {
    let snap = env.snapshot();
    let info = registry::type_info(env, type_oid)?;
    let is_domain = info.typtype == b'd';
    // `_pg_truetypid` / `_pg_truetypmod`, and the type that decides data_type / udt_*.
    let (true_oid, true_mod, base) = if is_domain {
        let b = registry::type_info(env, info.basetype)?;
        (info.basetype, info.typmod, Some(b))
    } else {
        (type_oid, typmod, None)
    };
    let shape = base.as_ref().unwrap_or(&info);

    let data_type = data_type_text(env, true_oid, shape)?;
    let enc_max = snap.database(env.database()).map(|db| encoding_max_length(db.encoding)).unwrap_or(4);

    let element = if data_type == "ARRAY" {
        let elem_info = registry::type_info(env, shape.elem)?;
        let elem_data_type = if elem_info.namespace == oids::PG_CATALOG_NAMESPACE {
            names::format_type(env, shape.elem, -1)?
        } else {
            "USER-DEFINED".to_string()
        };
        Some(Box::new(InfoSchemaType {
            data_type: elem_data_type,
            udt_schema: namespace_name(snap, elem_info.namespace)?.to_string(),
            udt_name: elem_info.name.to_string(),
            ..InfoSchemaType::default()
        }))
    } else {
        None
    };

    Ok(InfoSchemaType {
        data_type,
        character_maximum_length: pg_char_max_length(true_oid, true_mod),
        character_octet_length: pg_char_octet_length(true_oid, true_mod, enc_max),
        numeric_precision: pg_numeric_precision(true_oid, true_mod),
        numeric_precision_radix: pg_numeric_precision_radix(true_oid),
        numeric_scale: pg_numeric_scale(true_oid, true_mod),
        datetime_precision: pg_datetime_precision(true_oid, true_mod),
        interval_type: pg_interval_type(true_oid, true_mod)?,
        interval_precision: None,
        udt_schema: namespace_name(snap, shape.namespace)?.to_string(),
        udt_name: shape.name.to_string(),
        domain_schema: if is_domain { Some(namespace_name(snap, info.namespace)?.to_string()) } else { None },
        domain_name: if is_domain { Some(info.name.to_string()) } else { None },
        element,
    })
}

// ---------------------------------------------------------------------------------------------
// shared scan machinery
// ---------------------------------------------------------------------------------------------

/// Per-scan memo of [`describe_type_for_info_schema`].
#[derive(Default)]
struct TypeCache {
    map: HashMap<(Oid, i32), InfoSchemaType>,
}

impl TypeCache {
    fn get(&mut self, env: &CatalogEnv, oid: Oid, typmod: i32) -> Result<&InfoSchemaType> {
        let key = (oid, typmod);
        if let std::collections::hash_map::Entry::Vacant(e) = self.map.entry(key) {
            let v = describe_type_for_info_schema(env, oid, typmod)?;
            e.insert(v);
        }
        match self.map.get(&key) {
            Some(v) => Ok(v),
            None => Err(PgError::internal("information_schema type cache lost an entry")),
        }
    }
}

/// Current-user view of the catalog shared by all producers of this file.
/// `pg_relation_is_updatable` UPDATE | DELETE bits.
const UPDATE_DELETE_BITS: i32 = (1 << 2) | (1 << 4);

struct Cx<'a> {
    env: &'a CatalogEnv,
    snap: &'a CatalogSnapshot,
    graph: RoleGraph,
    user: Oid,
    db: String,
}

impl<'a> Cx<'a> {
    fn new(ctx: &'a ScanContext<'a>) -> Result<Cx<'a>> {
        let env: &'a CatalogEnv = ctx.env;
        let snap = env.snapshot();
        let db = snap
            .database(env.database())
            .map(|d| d.name.clone())
            .ok_or_else(|| PgError::internal(format!("cache lookup failed for database {}", env.database())))?;
        Ok(Cx { env, snap, graph: RoleGraph::build(snap, env.database())?, user: env.current_user(), db })
    }

    fn ns(&self, oid: Oid) -> Result<&'a str> {
        namespace_name(self.snap, oid)
    }

    /// `pg_has_role(owner, 'USAGE')`.
    fn has_role(&self, owner: Oid) -> Result<bool> {
        self.graph.has_privs_of_role(self.user, owner)
    }

    /// `pg_has_role(owner, 'USAGE') OR has_type_privilege(.., 'USAGE')`.
    fn type_usable(&self, owner: Oid, acl: Option<&Acl>) -> Result<bool> {
        if self.has_role(owner)? {
            return Ok(true);
        }
        let a = acl::effective_acl(AclObject::Type, owner, acl)?;
        Ok(acl::privilege_mask(&self.graph, self.user, owner, &a, acl_mode::USAGE, false)? != 0)
    }

    /// `pg_has_role(owner, 'USAGE') OR has_function_privilege(.., 'EXECUTE')`.
    fn function_executable(&self, owner: Oid, acl: Option<&Acl>) -> Result<bool> {
        if self.has_role(owner)? {
            return Ok(true);
        }
        let a = acl::effective_acl(AclObject::Function, owner, acl)?;
        Ok(acl::privilege_mask(&self.graph, self.user, owner, &a, acl_mode::EXECUTE, false)? != 0)
    }

    /// Does the current user hold any of SELECT/INSERT/UPDATE/REFERENCES on the whole relation?
    fn table_any_privilege(&self, rel: &Relation) -> Result<bool> {
        if self.graph.predefined_data_privileges(self.user) != 0 {
            return Ok(true);
        }
        let a = acl::effective_acl(AclObject::Table, rel.owner, rel.acl.as_ref())?;
        let mask = acl_mode::SELECT | acl_mode::INSERT | acl_mode::UPDATE | acl_mode::REFERENCES;
        Ok(acl::privilege_mask(&self.graph, self.user, rel.owner, &a, mask, false)? != 0)
    }

    /// Column-level privilege (the table-level one is checked by the caller).
    fn column_any_privilege(&self, rel: &Relation, col: &Column) -> Result<bool> {
        match &col.acl {
            Some(a) => {
                let mask = acl_mode::SELECT | acl_mode::INSERT | acl_mode::UPDATE | acl_mode::REFERENCES;
                Ok(acl::privilege_mask(&self.graph, self.user, rel.owner, a, mask, false)? != 0)
            }
            None => Ok(false),
        }
    }

    /// `pg_has_role(relowner) OR <table-level column privilege>`: true when every column of `rel`
    /// is visible without looking at column ACLs.
    fn relation_columns_visible(&self, rel: &Relation) -> Result<bool> {
        Ok(self.has_role(rel.owner)? || self.table_any_privilege(rel)?)
    }

    /// Owner of a type OID (builtin types: the bootstrap superuser).
    fn type_owner(&self, oid: Oid) -> Oid {
        match self.snap.user_type(oid) {
            Some(UserTypeRef::Type(o)) | Some(UserTypeRef::TypeArray(o)) => {
                self.snap.type_obj(o).map(|t| t.owner).unwrap_or(BOOTSTRAP_SUPERUSER)
            }
            Some(UserTypeRef::RowType(r)) | Some(UserTypeRef::RowTypeArray(r)) => {
                self.snap.relation(r).map(|r| r.owner).unwrap_or(BOOTSTRAP_SUPERUSER)
            }
            None => BOOTSTRAP_SUPERUSER,
        }
    }

    /// `coalesce(bt.typowner, t.typowner)`: the base type's owner for a domain.
    fn udt_owner(&self, oid: Oid) -> Result<Oid> {
        let info = registry::type_info(self.env, oid)?;
        if info.typtype == b'd' {
            Ok(self.type_owner(info.basetype))
        } else {
            Ok(self.type_owner(oid))
        }
    }

    /// `(collation schema, collation name)` unless the collation is NULL/default.
    fn collation(&self, oid: Oid) -> Result<Option<(&'a str, String)>> {
        if oid == 0 || oid == 100 {
            return Ok(None);
        }
        match self.snap.collation_info(oid) {
            Some(c) => {
                if c.namespace == oids::PG_CATALOG_NAMESPACE && c.name == "default" {
                    Ok(None)
                } else {
                    Ok(Some((self.ns(c.namespace)?, c.name)))
                }
            }
            None => Ok(None),
        }
    }

    /// Builtin then user relations, ascending OID.
    fn relations(&self) -> Vec<&'a Relation> {
        let system = builtin::builtin_relations().iter().map(|r| self.snap.relation(r.oid).unwrap_or(r));
        let mut v: Vec<&'a Relation> = system.collect();
        v.extend(self.snap.user_relations());
        v
    }

    /// `t.typtype = 'd' AND t.typnotnull` for a column type.
    fn domain_not_null(&self, oid: Oid) -> bool {
        match self.snap.type_obj(oid) {
            Some(TypeObj { def: TypeDef::Domain { not_null, .. }, .. }) => *not_null,
            _ => false,
        }
    }
}

fn is_column_relkind(k: RelKind) -> bool {
    matches!(k, RelKind::Table | RelKind::View | RelKind::ForeignTable | RelKind::PartitionedTable)
}

fn yes_no(b: bool) -> &'static str {
    if b {
        "YES"
    } else {
        "NO"
    }
}

fn int_opt(v: Option<i32>) -> Datum {
    d::opt_int4(v)
}

/// Text equality filter on column `name`, if the request carries one.
fn text_filter<'r>(req: &'r ScanRequest, schema: &builtin::SystemRel, name: &str) -> Option<&'r str> {
    let idx = schema.columns.iter().position(|c| c.name == name)?;
    match req.eq_on(idx) {
        Some(Datum::Text(s)) => Some(s.as_str()),
        _ => None,
    }
}

/// Sets the type-detail columns shared by columns/domains/element_types/attributes.
fn put_type(b: &mut RowBuilder, t: &InfoSchemaType) {
    b.set("data_type", d::text(&t.data_type))
        .set("character_maximum_length", int_opt(t.character_maximum_length))
        .set("character_octet_length", int_opt(t.character_octet_length))
        .set("numeric_precision", int_opt(t.numeric_precision))
        .set("numeric_precision_radix", int_opt(t.numeric_precision_radix))
        .set("numeric_scale", int_opt(t.numeric_scale))
        .set("datetime_precision", int_opt(t.datetime_precision))
        .set("interval_type", d::opt_text(t.interval_type.as_deref()))
        .set("interval_precision", int_opt(t.interval_precision));
}

fn put_collation(b: &mut RowBuilder, db: &str, coll: Option<(&str, &str)>) {
    if let Some((schema, name)) = coll {
        b.set("collation_catalog", d::text(db))
            .set("collation_schema", d::text(schema))
            .set("collation_name", d::text(name));
    }
}

// ---------------------------------------------------------------------------------------------
// columns
// ---------------------------------------------------------------------------------------------

define_vrel!(
    /// Producer for `information_schema.columns`.
    pub IsColumns => relid::IS_COLUMNS; scan(self, ctx, req) {
        let schema = self.schema()?;
        let cx = Cx::new(ctx)?;
        let want_table = text_filter(req, schema, "table_name");
        let want_schema = text_filter(req, schema, "table_schema");
        let mut types = TypeCache::default();
        let mut rows = Vec::new();
        for rel in cx.relations() {
            if !is_column_relkind(rel.kind) {
                continue;
            }
            if want_table.is_some_and(|w| w != rel.name) {
                continue;
            }
            let nsname = cx.ns(rel.namespace)?;
            if want_schema.is_some_and(|w| w != nsname) {
                continue;
            }
            let all_visible = cx.relation_columns_visible(rel)?;
            for col in &rel.columns {
                if col.dropped || col.attnum <= 0 {
                    continue;
                }
                if !all_visible && !cx.column_any_privilege(rel, col)? {
                    continue;
                }
                let t = types.get(cx.env, col.type_id.oid, col.type_id.typmod)?;
                let mut b = RowBuilder::new(schema);
                b.set("table_catalog", d::text(&cx.db))
                    .set("table_schema", d::text(nsname))
                    .set("table_name", d::text(&rel.name))
                    .set("column_name", d::text(&col.name))
                    .set("ordinal_position", d::int4(i32::from(col.attnum)));
                let expr = col.default.as_ref().map(|cd| cx.env.list_stored(TextOwner::Relation(rel.oid), &cd.expr));
                let expr = expr.as_deref();
                if col.generated.is_none() {
                    b.set("column_default", d::opt_text(expr));
                } else {
                    b.set("generation_expression", d::opt_text(expr));
                }
                let not_null = col.not_null || (t.domain_name.is_some() && cx.domain_not_null(col.type_id.oid));
                b.set("is_nullable", d::text(yes_no(!not_null)));
                put_type(&mut b, t);
                put_collation(&mut b, &cx.db, cx.collation(col.collation)?.as_ref().map(|(ns, name)| (*ns, name.as_str())));
                if let (Some(ds), Some(dn)) = (&t.domain_schema, &t.domain_name) {
                    b.set("domain_catalog", d::text(&cx.db))
                        .set("domain_schema", d::text(ds))
                        .set("domain_name", d::text(dn));
                }
                b.set("udt_catalog", d::text(&cx.db))
                    .set("udt_schema", d::text(&t.udt_schema))
                    .set("udt_name", d::text(&t.udt_name))
                    .set("dtd_identifier", d::text(&col.attnum.to_string()))
                    .set("is_self_referencing", d::text("NO"));
                match &col.identity {
                    Some(idn) => {
                        let generation = match idn.kind {
                            IdentityKind::Always => "ALWAYS",
                            IdentityKind::ByDefault => "BY DEFAULT",
                        };
                        b.set("is_identity", d::text("YES")).set("identity_generation", d::text(generation));
                        match cx.snap.sequence(idn.sequence) {
                            Some(seq) => {
                                b.set("identity_start", d::text(&seq.start.to_string()))
                                    .set("identity_increment", d::text(&seq.increment.to_string()))
                                    .set("identity_maximum", d::text(&seq.max.to_string()))
                                    .set("identity_minimum", d::text(&seq.min.to_string()))
                                    .set("identity_cycle", d::text(yes_no(seq.cycle)));
                            }
                            None => {
                                b.set("identity_cycle", d::text("NO"));
                            }
                        }
                    }
                    None => {
                        b.set("is_identity", d::text("NO")).set("identity_cycle", d::text("NO"));
                    }
                }
                b.set("is_generated", d::text(if col.generated.is_some() { "ALWAYS" } else { "NEVER" }))
                    .set("is_updatable", d::text(yes_no(match rel.kind {
                        RelKind::Table | RelKind::PartitionedTable => true,
                        RelKind::View => {
                            let events = ctx.session.view_updatable_events(rel.oid, false, Some(col.attnum))?;
                            events & UPDATE_DELETE_BITS == UPDATE_DELETE_BITS
                        }
                        _ => false,
                    })));
                rows.push(b.finish()?);
            }
        }
        Ok(rows)
});


#[path = "is_columns_views.rs"]
mod is_columns_views;
pub use is_columns_views::{
    IsColumnColumnUsage, IsColumnDomainUsage, IsColumnUdtUsage, IsDomainConstraints,
    IsDomainUdtUsage, IsDomains, IsElementTypes,
};
#[cfg(test)]
use is_columns_views::name_concat_oid;

/// Registry slice.
pub static RELATIONS: &[&dyn VirtualRelation] = &[
    &IsColumns,
    &IsElementTypes,
    &IsDomains,
    &IsDomainConstraints,
    &IsColumnDomainUsage,
    &IsColumnUdtUsage,
    &IsDomainUdtUsage,
    &IsColumnColumnUsage,
];

#[cfg(test)]
#[path = "is_columns_tests.rs"]
mod tests;
