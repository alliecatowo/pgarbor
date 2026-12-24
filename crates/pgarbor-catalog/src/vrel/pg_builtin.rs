//! Catalogs that list COMPILED-IN objects: `pg_collation`, `pg_am`, `pg_opclass`, `pg_opfamily`,
//! `pg_extension`, `pg_available_extensions`, `pg_available_extension_versions`. Lease CAT-35.
//! Data: `builtin::COLLATIONS`, `ACCESS_METHODS`, `OPCLASSES` (TextRows), `OPFAMILIES` (TextRows),
//! `EXTENSIONS`. All ordered by `oid`. `TextRows` cells are PG text-output strings: convert each with
//! `pgarbor_types::io::input(&ctx.io_ctx(), TypeId::new(col.type_oid, col.typmod), text)` using the
//! column types of `builtin::system_rel(rows.rel)`; `None` cell -> `Datum::Null`.
//!
//! - **pg_collation**: `BuiltinCollation` -> `oid, collname, collnamespace, collowner, collprovider`
//!   (`Char`), `collisdeterministic, collencoding` (-1 = any), `collcollate, collctype, colllocale,
//!   collicurules, collversion` (NULL when `None`). 800+ rows in PG; fast path eq `oid`/`collname`.
//! - **pg_am**: `BuiltinAm` -> `oid, amname, amhandler` = `pg_type::regproc_oid(handler)`, `amtype`
//!   (`Char`). PGArbor's `heap` (2) and `btree` (403) are real; hash/gist/gin/brin/spgist rows exist
//!   because PG lists them, although CREATE INDEX rejects them (0A000).
//! - **pg_opclass** / **pg_opfamily**: `OPCLASSES` / `OPFAMILIES` converted as above.
//! - **pg_extension**: `EXTENSIONS` (plpgsql 1.0): `oid, extname, extowner, extnamespace,
//!   extrelocatable, extversion, extconfig` NULL, `extcondition` NULL.
//! - **pg_available_extensions** / **pg_available_extension_versions**: the bundled extensions
//!   (`ddl::contrib::CONTROLS`) and every version `CREATE EXTENSION` can install.
use crate::ddl::contrib::CONTROLS;
use super::pg_type::regproc_oid;
use super::rowbuild::{d, RowBuilder};
use super::{Row, ScanContext, ScanRequest, VirtualRelation};
use crate::builtin::{self, relid, TextRows};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::{io, Datum, TypeId};

/// True unless the request has an equality filter on column `idx` that contradicts `oid`.
/// Ignoring a filter is always correct (the executor re-applies the WHERE clause).
fn oid_passes(req: &ScanRequest, idx: usize, oid: Oid) -> bool {
    match req.oid_eq_on(idx) {
        Some(want) => want == oid,
        None => true,
    }
}

/// True unless the request has a text equality filter on column `idx` that contradicts `name`.
fn text_passes(req: &ScanRequest, idx: usize, name: &str) -> bool {
    match req.eq_on(idx) {
        Some(Datum::Text(t)) => t.as_str() == name,
        _ => true,
    }
}

/// Rows of a builtin text-form table: every cell is converted with `io::input` using the column
/// type of the system relation `data.rel`; NULL cells become `Datum::Null`.
fn text_rows(ctx: &ScanContext, data: &TextRows, req: &ScanRequest) -> Result<Vec<Row>> {
    let schema = builtin::system_rel(data.rel).ok_or_else(|| {
        PgError::internal(format!("builtin text rows reference unknown relation {}", data.rel))
    })?;
    let io_ctx = ctx.io_ctx();
    let mut out = Vec::with_capacity(data.rows.len());
    for cells in data.rows {
        if cells.len() != schema.columns.len() {
            return Err(PgError::internal(format!(
                "builtin row of {} has {} cells, expected {}",
                schema.name,
                cells.len(),
                schema.columns.len()
            )));
        }
        let mut row: Row = Vec::with_capacity(cells.len());
        for (col, cell) in schema.columns.iter().zip(cells.iter()) {
            row.push(match cell {
                None => Datum::Null,
                Some(text) => io::input(&io_ctx, TypeId::new(col.type_oid, col.typmod), *text)?,
            });
        }
        if let Some(want) = req.oid_eq_on(0) {
            if !matches!(row.first(), Some(Datum::Oid(o)) if *o == want) {
                continue;
            }
        }
        out.push(row);
    }
    Ok(out)
}

/// Producer for `pg_collation`.
#[derive(Clone, Copy, Debug)]
pub struct PgCollation;

impl VirtualRelation for PgCollation {
    fn oid(&self) -> Oid {
        relid::PG_COLLATION
    }
    fn scan(&self, ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
        let schema = self.schema()?;
        let mut rows = Vec::with_capacity(builtin::COLLATIONS.len());
        for c in ctx.env.snapshot().all_collations() {
            if !oid_passes(req, 0, c.oid) || !text_passes(req, 1, &c.name) {
                continue;
            }
            let mut b = RowBuilder::new(schema);
            b.set("oid", d::oid(c.oid))
                .set("collname", d::name(&c.name))
                .set("collnamespace", d::oid(c.namespace))
                .set("collowner", d::oid(c.owner))
                .set("collprovider", d::char_(c.provider))
                .set("collisdeterministic", d::bool_(c.deterministic))
                .set("collencoding", d::int4(c.encoding))
                .set("collcollate", d::opt_text(c.collate.as_deref()))
                .set("collctype", d::opt_text(c.ctype.as_deref()))
                .set("colllocale", d::opt_text(c.locale.as_deref()))
                .set("collicurules", d::opt_text(c.icu_rules.as_deref()))
                .set("collversion", d::opt_text(c.version.as_deref()));
            rows.push(b.finish()?);
        }
        Ok(rows)
    }
}

/// Producer for `pg_am`.
#[derive(Clone, Copy, Debug)]
pub struct PgAm;

impl VirtualRelation for PgAm {
    fn oid(&self) -> Oid {
        relid::PG_AM
    }
    fn scan(&self, ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
        let schema = self.schema()?;
        let mut rows = Vec::with_capacity(builtin::ACCESS_METHODS.len());
        for am in builtin::ACCESS_METHODS {
            if !oid_passes(req, 0, am.oid) || !text_passes(req, 1, am.name) {
                continue;
            }
            let handler = regproc_oid(am.handler);
            if handler == 0 {
                return Err(PgError::internal(format!(
                    "builtin access method {} has unknown handler {}",
                    am.name, am.handler
                )));
            }
            let mut b = RowBuilder::new(schema);
            b.set("oid", d::oid(am.oid))
                .set("amname", d::name(am.name))
                .set("amhandler", d::oid(handler))
                .set("amtype", d::char_(am.amtype));
            rows.push(b.finish()?);
        }
        for am in ctx.env.snapshot().user_access_methods() {
            if !oid_passes(req, 0, am.oid) || !text_passes(req, 1, &am.name) {
                continue;
            }
            let mut b = RowBuilder::new(schema);
            b.set("oid", d::oid(am.oid))
                .set("amname", d::name(&am.name))
                .set("amhandler", d::oid(am.handler))
                .set("amtype", d::char_(if am.index { b'i' } else { b't' }));
            rows.push(b.finish()?);
        }
        Ok(rows)
    }
}

/// Producer for `pg_opclass`.
#[derive(Clone, Copy, Debug)]
pub struct PgOpclass;

impl VirtualRelation for PgOpclass {
    fn oid(&self) -> Oid {
        relid::PG_OPCLASS
    }
    fn scan(&self, ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
        let mut rows = text_rows(ctx, &builtin::OPCLASSES, req)?;
        apply_builtin_names(ctx, &mut rows);
        rows.extend(super::pg_ext::opclass_user_rows(ctx, req)?);
        Ok(rows)
    }
}

/// Columns 2..=4 of `pg_opclass` and `pg_opfamily` rows are name, namespace and owner.
fn apply_builtin_names(ctx: &ScanContext, rows: &mut [Row]) {
    for row in rows {
        let Some(&Datum::Oid(oid)) = row.first() else { continue };
        let Some(b) = ctx.env.builtin_named(oid) else { continue };
        if let [_, _, name, namespace, owner, ..] = row.as_mut_slice() {
            *name = crate::vrel::rowbuild::d::name(&b.name);
            (*namespace, *owner) = (Datum::Oid(b.namespace), Datum::Oid(b.owner));
        }
    }
}

/// Producer for `pg_opfamily`.
#[derive(Clone, Copy, Debug)]
pub struct PgOpfamily;

impl VirtualRelation for PgOpfamily {
    fn oid(&self) -> Oid {
        relid::PG_OPFAMILY
    }
    fn scan(&self, ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
        let mut rows = text_rows(ctx, &builtin::OPFAMILIES, req)?;
        // A built-in family that has a stored copy (after ALTER ... ADD/DROP) is listed from that copy.
        rows.retain(|row| !matches!(row.first(), Some(&Datum::Oid(oid)) if ctx.env.snapshot().user_opfamily(oid).is_some()));
        apply_builtin_names(ctx, &mut rows);
        rows.extend(super::pg_ext::opfamily_user_rows(ctx, req)?);
        Ok(rows)
    }
}

/// Producer for `pg_extension`.
#[derive(Clone, Copy, Debug)]
pub struct PgExtension;

impl VirtualRelation for PgExtension {
    fn oid(&self) -> Oid {
        relid::PG_EXTENSION
    }
    fn scan(&self, ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
        let schema = self.schema()?;
        let snap = ctx.env.snapshot();
        let mut rows = Vec::with_capacity(builtin::EXTENSIONS.len());
        for e in snap.builtin_extensions() {
            if !oid_passes(req, 0, e.oid) || !text_passes(req, 1, e.name) {
                continue;
            }
            // extconfig and extcondition stay NULL (RowBuilder default).
            let mut b = RowBuilder::new(schema);
            b.set("oid", d::oid(e.oid))
                .set("extname", d::name(e.name))
                .set("extowner", d::oid(snap.user_extension(e.oid).map_or(e.owner, |stored| stored.owner)))
                .set("extnamespace", d::oid(e.namespace))
                .set("extrelocatable", d::bool_(e.relocatable))
                .set("extversion", d::text(e.version));
            rows.push(b.finish()?);
        }
        rows.extend(super::pg_ext::extension_user_rows(ctx, schema, req)?);
        Ok(rows)
    }
}

/// Producer for `pg_available_extensions`.
#[derive(Clone, Copy, Debug)]
pub struct PgAvailableExtensions;

impl VirtualRelation for PgAvailableExtensions {
    fn oid(&self) -> Oid {
        relid::PG_AVAILABLE_EXTENSIONS
    }
    fn scan(&self, ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
        let schema = self.schema()?;
        let snap = ctx.env.snapshot();
        let mut rows = Vec::with_capacity(CONTROLS.len());
        for control in CONTROLS.iter().filter(|c| text_passes(req, 0, c.name)) {
            let mut b = RowBuilder::new(schema);
            b.set("name", d::name(control.name))
                .set("default_version", d::text(control.default_version()))
                .set("installed_version", d::opt_text(snap.installed_extension_version(control.name)))
                .set("comment", d::text(control.comment));
            rows.push(b.finish()?);
        }
        Ok(rows)
    }
}

/// Producer for `pg_available_extension_versions`.
#[derive(Clone, Copy, Debug)]
pub struct PgAvailableExtensionVersions;

impl VirtualRelation for PgAvailableExtensionVersions {
    fn oid(&self) -> Oid {
        relid::PG_AVAILABLE_EXTENSION_VERSIONS
    }
    fn scan(&self, ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
        let schema = self.schema()?;
        let snap = ctx.env.snapshot();
        let mut rows = Vec::new();
        for control in CONTROLS.iter().filter(|c| text_passes(req, 0, c.name)) {
            let installed = snap.installed_extension_version(control.name);
            for version in control.versions {
                let mut b = RowBuilder::new(schema);
                b.set("name", d::name(control.name))
                    .set("version", d::text(version))
                    .set("installed", d::bool_(installed == Some(version)))
                    .set("superuser", d::bool_(true))
                    .set("trusted", d::bool_(control.trusted))
                    .set("relocatable", d::bool_(control.relocatable))
                    .set("schema", control.schema.map_or(Datum::Null, d::name))
                    .set("requires", control.requires_datum())
                    .set("comment", d::text(control.comment));
                rows.push(b.finish()?);
            }
        }
        Ok(rows)
    }
}


/// Registry slice.
pub static RELATIONS: &[&dyn VirtualRelation] = &[
    &PgCollation,
    &PgAm,
    &PgOpclass,
    &PgOpfamily,
    &PgExtension,
    &PgAvailableExtensions,
    &PgAvailableExtensionVersions,
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::NullSessionInfo;
    use crate::testing;
    use pgarbor_types::IoConfig;

    /// Runs `f` with a context over a freshly bootstrapped catalog.
    fn with_ctx<R>(f: impl FnOnce(&ScanContext) -> R) -> R {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let cfg = IoConfig::default();
        let ctx = ScanContext { env: &env, session: &NullSessionInfo, io_config: &cfg };
        f(&ctx)
    }

    fn text_of(value: &Datum) -> Option<&str> {
        match value {
            Datum::Text(s) => Some(s.as_str()),
            _ => None,
        }
    }

    #[test]
    fn collation_rows_match_builtin_table() {
        with_ctx(|ctx| {
            let rows = PgCollation.scan(ctx, &ScanRequest::all()).expect("scan");
            assert_eq!(rows.len(), builtin::COLLATIONS.len());
            // "default" has no libc strings: NULL collcollate, encoding -1.
            let default = &rows[0];
            assert!(matches!(default[0], Datum::Oid(100)));
            assert_eq!(text_of(&default[1]), Some("default"));
            assert!(matches!(default[7], Datum::Null));
            assert!(matches!(default[6], Datum::Int4(-1)));
            // "C" carries collcollate = "C".
            let c = rows.iter().find(|r| text_of(&r[1]) == Some("C")).expect("C row");
            assert_eq!(text_of(&c[7]), Some("C"));
            assert!(matches!(c[4], Datum::Char(b'c')));
        });
    }

    #[test]
    fn collation_oid_filter_returns_one_row() {
        with_ctx(|ctx| {
            let req = ScanRequest { eq: vec![(0, Datum::Oid(950))] };
            let rows = PgCollation.scan(ctx, &req).expect("scan");
            assert_eq!(rows.len(), 1);
            assert_eq!(text_of(&rows[0][1]), Some("C"));
        });
    }

    #[test]
    fn am_rows_have_handlers_and_types() {
        with_ctx(|ctx| {
            let rows = PgAm.scan(ctx, &ScanRequest::all()).expect("scan");
            assert_eq!(rows.len(), builtin::ACCESS_METHODS.len());
            let btree = rows.iter().find(|r| matches!(r[0], Datum::Oid(403))).expect("btree");
            let bthandler = regproc_oid("bthandler");
            assert!(bthandler != 0);
            assert!(matches!(btree[2], Datum::Oid(h) if h == bthandler));
            assert!(matches!(btree[3], Datum::Char(b'i')));
            let heap = rows.iter().find(|r| matches!(r[0], Datum::Oid(2))).expect("heap");
            assert!(matches!(heap[3], Datum::Char(b't')));
        });
    }

    #[test]
    fn opclass_scan_follows_bootstrap_order() {
        // PG's integer_ops members come out as smallint, integer, bigint (pg_opclass.dat order).
        let oids: Vec<&str> = builtin::OPCLASSES.rows.iter().filter_map(|r| r[0]).collect();
        let at = |oid: &str| oids.iter().position(|o| *o == oid).expect("opclass present");
        assert!(at("1979") < at("1978"));
        assert!(at("1978") < at("3124"));
    }

    #[test]
    fn text_catalogs_convert_cells() {
        with_ctx(|ctx| {
            let opc = PgOpclass.scan(ctx, &ScanRequest::all()).expect("opclass");
            assert_eq!(opc.len(), builtin::OPCLASSES.rows.len());
            // Rows come in PG's heap order (pg_opclass.dat), which begins with an `array_ops`.
            assert_eq!(text_of(&opc[0][2]), Some("array_ops"));
            let int4 = opc.iter().find(|r| matches!(r[0], Datum::Oid(1978))).expect("int4_ops");
            assert_eq!(text_of(&int4[2]), Some("int4_ops"));
            assert!(matches!(int4[7], Datum::Bool(true)));

            let opf = PgOpfamily.scan(ctx, &ScanRequest::all()).expect("opfamily");
            assert_eq!(opf.len(), builtin::OPFAMILIES.rows.len());
            let filtered = PgOpfamily
                .scan(ctx, &ScanRequest { eq: vec![(0, Datum::Oid(397))] })
                .expect("filtered");
            assert_eq!(filtered.len(), 1);
            assert_eq!(text_of(&filtered[0][2]), Some("array_ops"));
        });
    }

    #[test]
    fn only_plpgsql_is_installed_of_the_bundled_extensions() {
        with_ctx(|ctx| {
            let ext = PgExtension.scan(ctx, &ScanRequest::all()).expect("extension");
            assert_eq!(ext.len(), 1);
            assert_eq!(text_of(&ext[0][1]), Some("plpgsql"));
            assert_eq!(text_of(&ext[0][5]), Some("1.0"));
            assert!(matches!(ext[0][6], Datum::Null));
            assert!(matches!(ext[0][7], Datum::Null));

            let avail = PgAvailableExtensions.scan(ctx, &ScanRequest::all()).expect("available");
            let avail: Vec<_> = avail.into_iter().filter(|r| text_of(&r[0]) == Some("plpgsql")).collect();
            assert_eq!(avail.len(), 1);
            assert_eq!(text_of(&avail[0][0]), Some("plpgsql"));
            assert_eq!(text_of(&avail[0][1]), Some("1.0"));
            assert_eq!(text_of(&avail[0][2]), Some("1.0"));
            assert_eq!(text_of(&avail[0][3]), Some("PL/pgSQL procedural language"));

            let versions = PgAvailableExtensionVersions.scan(ctx, &ScanRequest::all()).expect("versions");
            let versions: Vec<_> = versions.into_iter().filter(|r| text_of(&r[0]) == Some("plpgsql")).collect();
            assert_eq!(versions.len(), 1);
            assert!(matches!(versions[0][2], Datum::Bool(true)));
            assert!(matches!(versions[0][5], Datum::Bool(false)));
            assert_eq!(text_of(&versions[0][6]), Some("pg_catalog"));
            assert!(matches!(versions[0][7], Datum::Null));
        });
    }
}
