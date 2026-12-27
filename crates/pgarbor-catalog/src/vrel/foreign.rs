//! `pg_foreign_data_wrapper`, `pg_foreign_server`, `pg_foreign_table`, `pg_user_mapping(s)` and the `information_schema` views
//! over them.
//!
//! The views list an object when the current user has the privileges of its owner or USAGE on it.
//! Option values of a user mapping show only to the user it is for, to the owner of the server for the
//! mapping of PUBLIC, and to superusers.
use super::pg_class::keep_oid;
use super::rowbuild::{d, RowBuilder};
use super::{Row, ScanContext, ScanRequest, VirtualRelation};
use crate::acl::{self, AclObject, RoleGraph};
use crate::builtin::relid;
use crate::ddl::foreign::option_texts;
use crate::model::*;
use crate::snapshot::CatalogSnapshot;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::Datum;

/// `text[]` of an option list; NULL when it is empty.
pub(super) fn options_datum(options: &[(String, String)]) -> Datum {
    if options.is_empty() {
        return Datum::Null;
    }
    d::text_array(&option_texts(options))
}

fn tables(snap: &CatalogSnapshot) -> impl Iterator<Item = (&Relation, &ForeignTable)> {
    snap.data().relations.values().filter_map(|r| r.foreign.as_ref().map(|f| (r, f)))
}

struct Viewer<'a> {
    snap: &'a CatalogSnapshot,
    graph: RoleGraph,
    user: Oid,
    database: String,
}

impl<'a> Viewer<'a> {
    fn new(ctx: &ScanContext<'a>) -> Result<Viewer<'a>> {
        let snap = ctx.env.snapshot();
        let oid = ctx.env.database();
        let database =
            snap.database(oid).ok_or_else(|| PgError::internal(format!("database {oid} is not in the catalog")))?.name.clone();
        Ok(Viewer { snap, graph: RoleGraph::build(snap, oid)?, user: ctx.env.current_user(), database })
    }

    fn sees(&self, kind: AclObject, owner: Oid, stored: Option<&Acl>) -> Result<bool> {
        Ok(self.graph.has_privs_of_role(self.user, owner)?
            || acl::has_privilege(&self.graph, self.user, owner, &acl::effective_acl(kind, owner, stored)?, acl_mode::USAGE)?)
    }

    fn wrappers(&self) -> Result<Vec<&'a ForeignDataWrapper>> {
        let mut out = Vec::new();
        for w in self.snap.foreign_wrappers() {
            if self.sees(AclObject::ForeignDataWrapper, w.owner, w.acl.as_ref())? {
                out.push(w);
            }
        }
        Ok(out)
    }

    fn servers(&self) -> Result<Vec<&'a ForeignServer>> {
        let mut out = Vec::new();
        for s in self.snap.foreign_servers() {
            if self.sees(AclObject::ForeignServer, s.owner, s.acl.as_ref())? {
                out.push(s);
            }
        }
        Ok(out)
    }

    fn any_privilege(&self, kind: AclObject, owner: Oid, stored: Option<&Acl>, modes: &[u32]) -> Result<bool> {
        let acl = acl::effective_acl(kind, owner, stored)?;
        for mode in modes {
            if acl::has_privilege(&self.graph, self.user, owner, &acl, *mode)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The owner, any table privilege, or a privilege on any column.
    fn sees_table(&self, r: &Relation) -> Result<bool> {
        use acl_mode::*;
        if self.graph.has_privs_of_role(self.user, r.owner)?
            || self.any_privilege(
                AclObject::Table,
                r.owner,
                r.acl.as_ref(),
                &[SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER],
            )?
        {
            return Ok(true);
        }
        for c in r.columns.iter().filter(|c| !c.dropped) {
            if self.sees_column(r, c)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn sees_column(&self, r: &Relation, c: &Column) -> Result<bool> {
        use acl_mode::*;
        let modes = [SELECT, INSERT, UPDATE, REFERENCES];
        Ok(self.graph.has_privs_of_role(self.user, r.owner)?
            || self.any_privilege(AclObject::Table, r.owner, r.acl.as_ref(), &modes)?
            || self.any_privilege(AclObject::Column, r.owner, c.acl.as_ref(), &modes)?)
    }

    /// Mappings on the servers this user sees.
    fn mappings(&self) -> Result<Vec<(&'a UserMapping, &'a ForeignServer)>> {
        let servers = self.servers()?;
        Ok(self
            .snap
            .user_mappings()
            .filter_map(|m| servers.iter().find(|s| s.oid == m.server).map(|s| (m, *s)))
            .collect())
    }

    fn role(&self, oid: Oid) -> Datum {
        d::opt_text(self.snap.role_name(oid))
    }

    /// `authorization_identifier` of a mapping: unlike `pg_user_mappings` it says PUBLIC.
    fn mapping_role(&self, m: &UserMapping) -> Datum {
        if m.user == 0 { d::text("PUBLIC") } else { self.role(m.user) }
    }

    fn wrapper_name(&self, s: &ForeignServer) -> Datum {
        d::opt_text(self.snap.foreign_wrapper(s.wrapper).map(|w| w.name.as_str()))
    }

    fn mapping_values_visible(&self, m: &UserMapping, s: &ForeignServer, needs_usage: bool) -> Result<bool> {
        if self.graph.is_superuser(self.user) {
            return Ok(true);
        }
        if m.user == 0 {
            return self.graph.has_privs_of_role(self.user, s.owner);
        }
        Ok(m.user == self.user && (!needs_usage || self.sees(AclObject::ForeignServer, s.owner, s.acl.as_ref())?))
    }
}

#[derive(Clone, Copy)]
enum View {
    PgForeignDataWrapper,
    PgForeignServer,
    PgUserMapping,
    PgUserMappings,
    HelperWrappers,
    Wrappers,
    WrapperOptions,
    HelperServers,
    Servers,
    ServerOptions,
    HelperMappings,
    Mappings,
    MappingOptions,
    PgForeignTable,
    HelperTables,
    Tables,
    TableOptions,
    HelperColumns,
    ColumnOptions,
}

struct ForeignView(Oid, View);

impl VirtualRelation for ForeignView {
    fn oid(&self) -> Oid {
        self.0
    }

    fn scan(&self, ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
        let schema = self.schema()?;
        let snap = ctx.env.snapshot();
        let row = |cells: Vec<(&str, Datum)>| {
            let mut b = RowBuilder::new(schema);
            for (name, value) in cells {
                b.set(name, value);
            }
            b.finish()
        };
        // A heap scan returns rows in the order they were written: a changed row moves behind the others.
        let written = |rows: Result<Vec<Row>>| -> Result<Vec<Row>> {
            let versions = crate::row_versions::RowVersions::new(snap, self.0);
            let mut keyed = rows?.into_iter().map(|r| Ok((versions.of(&r)?, r))).collect::<Result<Vec<_>>>()?;
            keyed.sort_by_key(|(version, _)| *version);
            Ok(keyed.into_iter().map(|(_, r)| r).collect())
        };
        match self.1 {
            View::PgForeignDataWrapper => {
                return written(snap
                    .foreign_wrappers()
                    .filter(|w| keep_oid(req, 0, w.oid))
                    .map(|w| {
                        row(vec![
                            ("oid", d::oid(w.oid)),
                            ("fdwname", d::name(&w.name)),
                            ("fdwowner", d::oid(w.owner)),
                            ("fdwhandler", d::oid(w.handler)),
                            ("fdwvalidator", d::oid(w.validator)),
                            ("fdwacl", d::acl_array(w.acl.as_ref())),
                            ("fdwoptions", options_datum(&w.options)),
                        ])
                    })
                    .collect());
            }
            View::PgForeignServer => {
                return written(snap
                    .foreign_servers()
                    .filter(|s| keep_oid(req, 0, s.oid))
                    .map(|s| {
                        row(vec![
                            ("oid", d::oid(s.oid)),
                            ("srvname", d::name(&s.name)),
                            ("srvowner", d::oid(s.owner)),
                            ("srvfdw", d::oid(s.wrapper)),
                            ("srvtype", d::opt_text(s.server_type.as_deref())),
                            ("srvversion", d::opt_text(s.version.as_deref())),
                            ("srvacl", d::acl_array(s.acl.as_ref())),
                            ("srvoptions", options_datum(&s.options)),
                        ])
                    })
                    .collect());
            }
            View::PgUserMapping => {
                return written(snap
                    .user_mappings()
                    .filter(|m| keep_oid(req, 0, m.oid))
                    .map(|m| {
                        row(vec![
                            ("oid", d::oid(m.oid)),
                            ("umuser", d::oid(m.user)),
                            ("umserver", d::oid(m.server)),
                            ("umoptions", options_datum(&m.options)),
                        ])
                    })
                    .collect());
            }
            View::PgForeignTable => {
                return tables(snap)
                    .filter(|(r, _)| keep_oid(req, 0, r.oid))
                    .map(|(r, f)| {
                        row(vec![
                            ("ftrelid", d::oid(r.oid)),
                            ("ftserver", d::oid(f.server)),
                            ("ftoptions", options_datum(&f.options)),
                        ])
                    })
                    .collect();
            }
            _ => {}
        }
        let v = Viewer::new(ctx)?;
        let catalog = || d::text(&v.database);
        let option_rows = |key: Vec<(&'static str, Datum)>, options: &[(String, String)], shown: bool| -> Result<Vec<Row>> {
            options
                .iter()
                .map(|(name, value)| {
                    let mut cells = key.clone();
                    cells.push(("option_name", d::text(name)));
                    cells.push(("option_value", if shown { d::text(value) } else { Datum::Null }));
                    row(cells)
                })
                .collect()
        };
        let mut rows = Vec::new();
        match self.1 {
            View::HelperWrappers | View::Wrappers => {
                for w in v.wrappers()? {
                    let mut cells = vec![
                        ("foreign_data_wrapper_catalog", catalog()),
                        ("foreign_data_wrapper_name", d::text(&w.name)),
                        ("authorization_identifier", v.role(w.owner)),
                        ("foreign_data_wrapper_language", d::text("c")),
                    ];
                    if matches!(self.1, View::HelperWrappers) {
                        cells.push(("oid", d::oid(w.oid)));
                        cells.push(("fdwowner", d::oid(w.owner)));
                        cells.push(("fdwoptions", options_datum(&w.options)));
                    } else {
                        cells.push(("library_name", Datum::Null));
                    }
                    rows.push(row(cells)?);
                }
            }
            View::WrapperOptions => {
                for w in v.wrappers()? {
                    let key = vec![("foreign_data_wrapper_catalog", catalog()), ("foreign_data_wrapper_name", d::text(&w.name))];
                    rows.extend(option_rows(key, &w.options, true)?);
                }
            }
            View::HelperServers | View::Servers => {
                for s in v.servers()? {
                    let mut cells = vec![
                        ("foreign_server_catalog", catalog()),
                        ("foreign_server_name", d::text(&s.name)),
                        ("foreign_data_wrapper_catalog", catalog()),
                        ("foreign_data_wrapper_name", v.wrapper_name(s)),
                        ("foreign_server_type", d::opt_text(s.server_type.as_deref())),
                        ("foreign_server_version", d::opt_text(s.version.as_deref())),
                        ("authorization_identifier", v.role(s.owner)),
                    ];
                    if matches!(self.1, View::HelperServers) {
                        cells.push(("oid", d::oid(s.oid)));
                        cells.push(("srvoptions", options_datum(&s.options)));
                    }
                    rows.push(row(cells)?);
                }
            }
            View::ServerOptions => {
                for s in v.servers()? {
                    let key = vec![("foreign_server_catalog", catalog()), ("foreign_server_name", d::text(&s.name))];
                    rows.extend(option_rows(key, &s.options, true)?);
                }
            }
            View::HelperMappings | View::Mappings => {
                for (m, s) in v.mappings()? {
                    let mut cells = vec![
                        ("authorization_identifier", v.mapping_role(m)),
                        ("foreign_server_catalog", catalog()),
                        ("foreign_server_name", d::text(&s.name)),
                    ];
                    if matches!(self.1, View::HelperMappings) {
                        cells.push(("oid", d::oid(m.oid)));
                        cells.push(("umoptions", options_datum(&m.options)));
                        cells.push(("umuser", d::oid(m.user)));
                        cells.push(("srvowner", v.role(s.owner)));
                    }
                    rows.push(row(cells)?);
                }
            }
            View::MappingOptions => {
                for (m, s) in v.mappings()? {
                    let key = vec![
                        ("authorization_identifier", v.mapping_role(m)),
                        ("foreign_server_catalog", catalog()),
                        ("foreign_server_name", d::text(&s.name)),
                    ];
                    rows.extend(option_rows(key, &m.options, v.mapping_values_visible(m, s, false)?)?);
                }
            }
            View::PgUserMappings => {
                for m in snap.user_mappings() {
                    let Some(s) = snap.foreign_server(m.server) else { continue };
                    let shown = v.mapping_values_visible(m, s, true)?;
                    rows.push(row(vec![
                        ("umid", d::oid(m.oid)),
                        ("srvid", d::oid(s.oid)),
                        ("srvname", d::name(&s.name)),
                        ("umuser", d::oid(m.user)),
                        ("usename", d::name(&snap.mapping_user_name(m.user))),
                        ("umoptions", if shown { options_datum(&m.options) } else { Datum::Null }),
                    ])?);
                }
            }
            View::HelperTables | View::Tables | View::TableOptions => {
                for (r, f) in tables(snap) {
                    if !v.sees_table(r)? {
                        continue;
                    }
                    let key = vec![
                        ("foreign_table_catalog", catalog()),
                        ("foreign_table_schema", d::opt_text(snap.namespace(r.namespace).map(|n| n.name.as_str()))),
                        ("foreign_table_name", d::text(&r.name)),
                    ];
                    if matches!(self.1, View::TableOptions) {
                        rows.extend(option_rows(key, &f.options, true)?);
                        continue;
                    }
                    let mut cells = key;
                    cells.push(("foreign_server_catalog", catalog()));
                    cells.push(("foreign_server_name", d::opt_text(snap.foreign_server(f.server).map(|s| s.name.as_str()))));
                    if matches!(self.1, View::HelperTables) {
                        cells.push(("ftoptions", options_datum(&f.options)));
                        cells.push(("authorization_identifier", v.role(r.owner)));
                    }
                    rows.push(row(cells)?);
                }
            }
            View::HelperColumns | View::ColumnOptions => {
                for (r, f) in tables(snap) {
                    let schema_name = snap.namespace(r.namespace).map(|n| n.name.as_str());
                    for c in r.columns.iter().filter(|c| !c.dropped) {
                        if !v.sees_column(r, c)? {
                            continue;
                        }
                        let options = f.columns.get(&c.attnum).map_or(&[][..], |o| o.as_slice());
                        if matches!(self.1, View::HelperColumns) {
                            rows.push(row(vec![
                                ("nspname", schema_name.map_or(Datum::Null, d::name)),
                                ("relname", d::name(&r.name)),
                                ("attname", d::name(&c.name)),
                                ("attfdwoptions", options_datum(options)),
                            ])?);
                            continue;
                        }
                        let key = vec![
                            ("table_catalog", catalog()),
                            ("table_schema", d::opt_text(schema_name)),
                            ("table_name", d::text(&r.name)),
                            ("column_name", d::text(&c.name)),
                        ];
                        rows.extend(option_rows(key, options, true)?);
                    }
                }
            }
            View::PgForeignDataWrapper | View::PgForeignServer | View::PgUserMapping | View::PgForeignTable => {}
        }
        Ok(rows)
    }
}

pub static RELATIONS: &[&dyn VirtualRelation] = &[
    &ForeignView(relid::PG_FOREIGN_DATA_WRAPPER, View::PgForeignDataWrapper),
    &ForeignView(relid::PG_FOREIGN_SERVER, View::PgForeignServer),
    &ForeignView(relid::PG_USER_MAPPING, View::PgUserMapping),
    &ForeignView(relid::PG_USER_MAPPINGS, View::PgUserMappings),
    &ForeignView(relid::IS_PRIV_PG_FOREIGN_DATA_WRAPPERS, View::HelperWrappers),
    &ForeignView(relid::IS_FOREIGN_DATA_WRAPPERS, View::Wrappers),
    &ForeignView(relid::IS_FOREIGN_DATA_WRAPPER_OPTIONS, View::WrapperOptions),
    &ForeignView(relid::IS_PRIV_PG_FOREIGN_SERVERS, View::HelperServers),
    &ForeignView(relid::IS_FOREIGN_SERVERS, View::Servers),
    &ForeignView(relid::IS_FOREIGN_SERVER_OPTIONS, View::ServerOptions),
    &ForeignView(relid::IS_PRIV_PG_USER_MAPPINGS, View::HelperMappings),
    &ForeignView(relid::IS_USER_MAPPINGS, View::Mappings),
    &ForeignView(relid::IS_USER_MAPPING_OPTIONS, View::MappingOptions),
    &ForeignView(relid::PG_FOREIGN_TABLE, View::PgForeignTable),
    &ForeignView(relid::IS_PRIV_PG_FOREIGN_TABLES, View::HelperTables),
    &ForeignView(relid::IS_FOREIGN_TABLES, View::Tables),
    &ForeignView(relid::IS_FOREIGN_TABLE_OPTIONS, View::TableOptions),
    &ForeignView(relid::IS_PRIV_PG_FOREIGN_TABLE_COLUMNS, View::HelperColumns),
    &ForeignView(relid::IS_COLUMN_OPTIONS, View::ColumnOptions),
];
