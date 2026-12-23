//! Publications: PG `commands/publicationcmds.c` CREATE, ALTER and DROP PUBLICATION, with the option
//! parsing of `parse_publication_options`. The binder resolves the object list (names, inheritance
//! children and row filters); ownership, membership and column lists are checked here
//! (`PublicationAddTables`, `publication_add_relation`, `publication_add_schema`).

use super::ext_operator::def_string;
use super::ext_spec::{AlterExt, DefItem, DefVal, PubMemberOp, PubTableSpec};
use super::schema::{check_can_set_role, check_database_create};
use super::range_type::conflicting_options;
use crate::acl::RoleGraph;
use crate::errors;
use crate::model::ext::{ExtObject, Publication, PublicationRel, PublicationSchema};
use crate::model::relation::{GeneratedKind, Persistence, RelKind, Relation};
use crate::model::{ObjClass, ObjectAddress};
use crate::txn::CatalogTxn;
use crate::DropBehavior;
use pgarbor_common::{Oid, PgError, Result, SqlState};

/// The options a WITH list names. `None` means the option was not written, so ALTER keeps the
/// stored value and CREATE uses the default. `actions` is in the order insert, update, delete,
/// truncate.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct GivenOptions {
    pub actions: Option<[bool; 4]>,
    pub via_partition_root: Option<bool>,
    pub generated_stored: Option<bool>,
}

/// `defGetBoolean`: a missing value means true; otherwise the usual boolean spellings.
fn def_bool(d: &DefItem) -> Result<bool> {
    let text = match &d.value {
        None => return Ok(true),
        Some(_) => def_string(d)?.to_ascii_lowercase(),
    };
    match text.as_str() {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" => Ok(false),
        _ => Err(PgError::new(SqlState::SYNTAX_ERROR, format!("{} requires a Boolean value", d.name))),
    }
}

/// `SplitIdentifierString` over a `publish` list: comma-separated identifiers, folded to lower
/// case unless double-quoted.
fn split_identifiers(text: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut rest = text.trim_start_matches(|c: char| c.is_ascii_whitespace());
    if rest.is_empty() {
        return Some(out);
    }
    loop {
        if let Some(mut quoted) = rest.strip_prefix('"') {
            let mut item = String::new();
            loop {
                let end = quoted.find('"')?;
                item.push_str(&quoted[..end]);
                quoted = &quoted[end + 1..];
                match quoted.strip_prefix('"') {
                    Some(more) => {
                        item.push('"');
                        quoted = more;
                    }
                    None => break,
                }
            }
            out.push(item);
            rest = quoted;
        } else {
            let end = rest.find(|c: char| c == ',' || c.is_ascii_whitespace()).unwrap_or(rest.len());
            if end == 0 {
                return None;
            }
            out.push(rest[..end].to_ascii_lowercase());
            rest = &rest[end..];
        }
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
        if rest.is_empty() {
            return Some(out);
        }
        rest = rest.strip_prefix(',')?.trim_start_matches(|c: char| c.is_ascii_whitespace());
        if rest.is_empty() {
            return None;
        }
    }
}

/// `parse_publication_options`: the WITH list of CREATE and ALTER PUBLICATION.
pub(crate) fn parse_publication_options(defs: &[DefItem]) -> Result<GivenOptions> {
    let mut opts = GivenOptions::default();
    for d in defs {
        match d.name.as_str() {
            "publish" => {
                if opts.actions.is_some() {
                    return Err(conflicting_options(d));
                }
                // Only the listed actions are published.
                let mut actions = [false; 4];
                let text = def_string(d)?;
                let Some(names) = split_identifiers(&text) else {
                    return Err(PgError::new(SqlState::SYNTAX_ERROR, "invalid list syntax in parameter \"publish\""));
                };
                for name in names {
                    let slot = match name.as_str() {
                        "insert" => 0,
                        "update" => 1,
                        "delete" => 2,
                        "truncate" => 3,
                        _ => {
                            return Err(PgError::new(
                                SqlState::SYNTAX_ERROR,
                                format!("unrecognized value for publication option \"publish\": \"{name}\""),
                            ))
                        }
                    };
                    actions[slot] = true;
                }
                opts.actions = Some(actions);
            }
            "publish_via_partition_root" => {
                if opts.via_partition_root.is_some() {
                    return Err(conflicting_options(d));
                }
                opts.via_partition_root = Some(def_bool(d)?);
            }
            "publish_generated_columns" => {
                if opts.generated_stored.is_some() {
                    return Err(conflicting_options(d));
                }
                let value = if d.value.is_some() { def_string(d)? } else { String::new() };
                opts.generated_stored = Some(match value.to_ascii_lowercase().as_str() {
                    "none" => false,
                    "stored" => true,
                    _ => {
                        return Err(PgError::new(
                            SqlState::SYNTAX_ERROR,
                            format!("invalid value for publication parameter \"publish_generated_columns\": \"{value}\""),
                        )
                        .with_detail("Valid values are \"none\" and \"stored\"."))
                    }
                });
            }
            other => {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("unrecognized publication parameter: \"{other}\""),
                ))
            }
        }
    }
    Ok(opts)
}

/// `publish_via_partition_root` of a CREATE PUBLICATION WITH list, which decides what a row filter or
/// column list may name before the publication exists.
pub fn via_partition_root(defs: &[DefItem]) -> Result<bool> {
    Ok(parse_publication_options(defs)?.via_partition_root.unwrap_or(false))
}

fn does_not_exist(name: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("publication \"{name}\" does not exist"))
}

fn not_superuser_owner(publication: &Publication) -> PgError {
    let message = format!("permission denied to change owner of publication \"{}\"", publication.name);
    PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, message)
        .with_hint("The owner of a FOR ALL TABLES publication must be a superuser.")
}

impl CatalogTxn<'_> {
    fn publication_by_name(&mut self, name: &str) -> Result<Option<Publication>> {
        Ok(self.snapshot()?.publications().into_iter().find(|p| p.name == name).cloned())
    }

    /// The stored publication `name`: 42704 when missing, 42501 unless the current user owns it.
    /// PG `object_ownercheck`: the current role has the privileges of `owner`.
    fn owns_publication(&mut self, owner: Oid) -> Result<bool> {
        let database = self.session_database()?;
        let snap = self.snapshot()?;
        RoleGraph::build(&snap, database)?.has_privs_of_role(self.current_user(), owner)
    }

    fn owned_publication(&mut self, name: &str) -> Result<Publication> {
        let publication = self.publication_by_name(name)?.ok_or_else(|| does_not_exist(name))?;
        if !self.owns_publication(publication.owner)? {
            return Err(errors::must_be_owner("publication", name));
        }
        Ok(publication)
    }

    /// CREATE PUBLICATION name [FOR ...] [WITH (options)] (`CreatePublication`).
    pub fn create_publication(
        &mut self,
        name: &str,
        all_tables: bool,
        defs: &[DefItem],
        tables: &[PubTableSpec],
        schemas: &[Oid],
    ) -> Result<ObjectAddress> {
        let snap = self.snapshot()?;
        let database = self.session_database()?;
        let graph = RoleGraph::build(&snap, database)?;
        check_database_create(&snap, &graph, database, self.current_user())?;
        if all_tables && !self.current_is_superuser_ext()? {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                "must be superuser to create FOR ALL TABLES publication",
            ));
        }
        if self.publication_by_name(name)?.is_some() {
            return Err(PgError::new(SqlState::DUPLICATE_OBJECT, format!("publication \"{name}\" already exists")));
        }
        let given = parse_publication_options(defs)?;
        let [insert, update, delete, truncate] = given.actions.unwrap_or([true; 4]);
        let oid = self.new_oid()?;
        let owner = self.current_user();
        let publication = Publication {
            oid,
            name: name.into(),
            owner,
            all_tables,
            insert,
            update,
            delete,
            truncate,
            via_partition_root: given.via_partition_root.unwrap_or(false),
            generated_stored: given.generated_stored.unwrap_or(false),
        };
        if !schemas.is_empty() && !self.current_is_superuser_ext()? {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                "must be superuser to create FOR TABLES IN SCHEMA publication",
            ));
        }
        self.check_column_lists(&publication.name, tables, !schemas.is_empty(), publication.via_partition_root)?;
        self.put_ext(ExtObject::Publication(publication.clone()))?;
        self.add_publication_tables(&publication, tables, true)?;
        self.add_publication_schemas(&publication, schemas, true)?;
        Ok(ObjectAddress::new(ObjClass::Publication, oid))
    }

    /// `CheckPubRelationColumnList`.
    fn check_column_lists(
        &mut self,
        pubname: &str,
        tables: &[PubTableSpec],
        publish_schema: bool,
        via_root: bool,
    ) -> Result<()> {
        let snap = self.snapshot()?;
        for table in tables.iter().filter(|t| t.columns.is_some()) {
            let rel = snap.relation(table.relid).ok_or_else(|| errors::cache_lookup_failed("relation", table.relid))?;
            let detail = if publish_schema {
                "Column lists cannot be specified in publications containing FOR TABLES IN SCHEMA elements."
            } else if !via_root && rel.kind == RelKind::PartitionedTable {
                "Column lists cannot be specified for partitioned tables when publish_via_partition_root is false."
            } else {
                continue;
            };
            let schema = snap.namespace(rel.namespace).map(|n| n.name.clone()).unwrap_or_default();
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("cannot use column list for relation \"{schema}.{}\" in publication \"{pubname}\"", rel.name),
            )
            .with_detail(detail));
        }
        Ok(())
    }

    fn publication_member(&mut self, publication: Oid, relid: Oid) -> Result<Option<PublicationRel>> {
        let snap = self.snapshot()?;
        Ok(snap.publication_rels().into_iter().find(|r| r.publication == publication && r.relid == relid).cloned())
    }

    fn publication_member_schemas(&mut self, publication: Oid) -> Result<Vec<PublicationSchema>> {
        let snap = self.snapshot()?;
        Ok(snap.publication_schemas().into_iter().filter(|r| r.publication == publication).cloned().collect())
    }

    /// `PublicationAddTables` over `publication_add_relation`.
    fn add_publication_tables(
        &mut self,
        publication: &Publication,
        tables: &[PubTableSpec],
        if_not_exists: bool,
    ) -> Result<()> {
        for table in tables {
            self.require_owner(&ObjectAddress::relation(table.relid))?;
            let snap = self.snapshot()?;
            let rel = snap.relation(table.relid).ok_or_else(|| errors::cache_lookup_failed("relation", table.relid))?;
            if self.publication_member(publication.oid, table.relid)?.is_some() {
                if if_not_exists {
                    continue;
                }
                return Err(PgError::new(
                    SqlState::DUPLICATE_OBJECT,
                    format!("relation \"{}\" is already member of publication \"{}\"", rel.name, publication.name),
                ));
            }
            check_publishable(&snap, rel)?;
            let columns = match &table.columns {
                Some(names) => Some(column_list(rel, names)?),
                None => None,
            };
            let oid = self.new_oid()?;
            self.put_ext(ExtObject::PublicationRel(PublicationRel {
                oid,
                publication: publication.oid,
                relid: table.relid,
                columns,
                qual: table.qual.clone(),
            }))?;
        }
        Ok(())
    }

    /// `PublicationAddSchemas` over `publication_add_schema`.
    fn add_publication_schemas(&mut self, publication: &Publication, schemas: &[Oid], if_not_exists: bool) -> Result<()> {
        for &schema in schemas {
            let snap = self.snapshot()?;
            let name = snap.namespace(schema).map(|n| n.name.clone()).ok_or_else(|| errors::cache_lookup_failed("schema", schema))?;
            if self.publication_member_schemas(publication.oid)?.iter().any(|r| r.schema == schema) {
                if if_not_exists {
                    continue;
                }
                return Err(PgError::new(
                    SqlState::DUPLICATE_OBJECT,
                    format!("schema \"{name}\" is already member of publication \"{}\"", publication.name),
                ));
            }
            let refused = if name == "pg_catalog" || name == "pg_toast" {
                Some("This operation is not supported for system schemas.")
            } else if name.starts_with("pg_temp_") || name.starts_with("pg_toast_temp_") {
                Some("Temporary schemas cannot be replicated.")
            } else {
                None
            };
            if let Some(detail) = refused {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("cannot add schema \"{name}\" to publication"),
                )
                .with_detail(detail));
            }
            let oid = self.new_oid()?;
            self.put_ext(ExtObject::PublicationSchema(PublicationSchema { oid, publication: publication.oid, schema }))?;
        }
        Ok(())
    }

    /// ALTER PUBLICATION name ADD | DROP | SET object list (`AlterPublicationTables`, then
    /// `AlterPublicationSchemas`).
    pub fn alter_publication_members(
        &mut self,
        name: &str,
        op: PubMemberOp,
        tables: &[PubTableSpec],
        schemas: &[Oid],
    ) -> Result<()> {
        let publication = self.owned_publication(name)?;
        if op != PubMemberOp::Drop && !schemas.is_empty() && !self.current_is_superuser_ext()? {
            return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "must be superuser to add or set schemas"));
        }
        if publication.all_tables {
            let kind = if !schemas.is_empty() { Some("Schemas") } else { (!tables.is_empty()).then_some("Tables") };
            if let Some(kind) = kind {
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("publication \"{name}\" is defined as FOR ALL TABLES"),
                )
                .with_detail(format!("{kind} cannot be added to or dropped from FOR ALL TABLES publications.")));
            }
        }
        let via_root = publication.via_partition_root;
        let oid = publication.oid;
        match op {
            PubMemberOp::Add if !tables.is_empty() => {
                let publish_schema = !schemas.is_empty() || !self.publication_member_schemas(oid)?.is_empty();
                self.check_column_lists(name, tables, publish_schema, via_root)?;
                self.add_publication_tables(&publication, tables, false)?;
            }
            PubMemberOp::Drop => {
                let mut targets = Vec::new();
                for table in tables {
                    let relname = self.snapshot()?.relation(table.relid).map(|r| r.name.clone()).unwrap_or_default();
                    if table.columns.is_some() {
                        return Err(PgError::new(
                            SqlState::SYNTAX_ERROR,
                            "column list must not be specified in ALTER PUBLICATION ... DROP",
                        ));
                    }
                    let Some(member) = self.publication_member(oid, table.relid)? else {
                        return Err(PgError::new(
                            SqlState::UNDEFINED_OBJECT,
                            format!("relation \"{relname}\" is not part of the publication"),
                        ));
                    };
                    if table.has_where {
                        return Err(PgError::new(
                            SqlState::SYNTAX_ERROR,
                            "cannot use a WHERE clause when removing a table from a publication",
                        ));
                    }
                    targets.push(ObjectAddress::new(ObjClass::PublicationRel, member.oid));
                }
                if !targets.is_empty() {
                    self.drop_objects(&targets, DropBehavior::Cascade)?;
                }
            }
            PubMemberOp::Set => {
                self.check_column_lists(name, tables, !schemas.is_empty(), via_root)?;
                let snap = self.snapshot()?;
                let mut targets = Vec::new();
                for old in snap.publication_rels().into_iter().filter(|r| r.publication == oid) {
                    let mut kept = false;
                    for new in tables.iter().filter(|t| t.relid == old.relid) {
                        let columns = match (&new.columns, snap.relation(new.relid)) {
                            (Some(names), Some(rel)) => Some(column_list(rel, names)?),
                            _ => None,
                        };
                        let same_qual = old.qual.as_ref().map(|q| &q.sql) == new.qual.as_ref().map(|q| &q.sql);
                        kept = columns == old.columns && same_qual;
                    }
                    if !kept {
                        targets.push(ObjectAddress::new(ObjClass::PublicationRel, old.oid));
                    }
                }
                if !targets.is_empty() {
                    self.drop_objects(&targets, DropBehavior::Cascade)?;
                }
                self.add_publication_tables(&publication, tables, true)?;
            }
            PubMemberOp::Add => {}
        }
        match op {
            PubMemberOp::Add if !schemas.is_empty() => {
                let snap = self.snapshot()?;
                if snap.publication_rels().iter().any(|r| r.publication == oid && r.columns.is_some()) {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("cannot add schema to publication \"{name}\""),
                    )
                    .with_detail("Schemas cannot be added if any tables that specify a column list are already part of the publication."));
                }
                self.add_publication_schemas(&publication, schemas, false)?;
            }
            PubMemberOp::Add => {}
            PubMemberOp::Drop | PubMemberOp::Set => {
                let old = self.publication_member_schemas(oid)?;
                let mut targets = Vec::new();
                if op == PubMemberOp::Drop {
                    for schema in schemas {
                        let Some(member) = old.iter().find(|r| r.schema == *schema) else {
                            let schema = self.snapshot()?.namespace(*schema).map(|n| n.name.clone()).unwrap_or_default();
                            return Err(PgError::new(
                                SqlState::UNDEFINED_OBJECT,
                                format!("tables from schema \"{schema}\" are not part of the publication"),
                            ));
                        };
                        targets.push(ObjectAddress::new(ObjClass::PublicationNamespace, member.oid));
                    }
                } else {
                    targets.extend(
                        old.iter()
                            .filter(|r| !schemas.contains(&r.schema))
                            .map(|r| ObjectAddress::new(ObjClass::PublicationNamespace, r.oid)),
                    );
                }
                if !targets.is_empty() {
                    self.drop_objects(&targets, DropBehavior::Cascade)?;
                }
                if op == PubMemberOp::Set {
                    self.add_publication_schemas(&publication, schemas, true)?;
                }
            }
        }
        Ok(())
    }

    /// ALTER PUBLICATION name SET (options) (`AlterPublicationOptions`): only the written options change.
    pub fn alter_publication_options(&mut self, name: &str, defs: &[DefItem]) -> Result<()> {
        let mut publication = self.owned_publication(name)?;
        let given = parse_publication_options(defs)?;
        if !publication.all_tables && given.via_partition_root == Some(false) {
            let snap = self.snapshot()?;
            for member in snap.publication_rels().into_iter().filter(|r| r.publication == publication.oid) {
                let Some(rel) = snap.relation(member.relid).filter(|r| r.kind == RelKind::PartitionedTable) else {
                    continue;
                };
                let clause = if member.qual.is_some() {
                    "a WHERE clause"
                } else if member.columns.is_some() {
                    "a column list"
                } else {
                    continue;
                };
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("cannot set parameter \"publish_via_partition_root\" to false for publication \"{name}\""),
                )
                .with_detail(format!(
                    "The publication contains {clause} for partitioned table \"{}\", which is not allowed when \"publish_via_partition_root\" is false.",
                    rel.name
                )));
            }
        }
        if let Some([insert, update, delete, truncate]) = given.actions {
            publication.insert = insert;
            publication.update = update;
            publication.delete = delete;
            publication.truncate = truncate;
        }
        if let Some(via) = given.via_partition_root {
            publication.via_partition_root = via;
        }
        if let Some(stored) = given.generated_stored {
            publication.generated_stored = stored;
        }
        self.put_ext(ExtObject::Publication(publication))
    }

    /// ALTER PUBLICATION name RENAME TO / OWNER TO (`RenamePublication`, `AlterPublicationOwner`).
    pub fn alter_publication(&mut self, name: &str, action: &AlterExt) -> Result<()> {
        let mut publication = self.owned_publication(name)?;
        match action {
            AlterExt::Rename(new_name) => {
                let database = self.session_database()?;
                let snap = self.snapshot()?;
                check_database_create(&snap, &RoleGraph::build(&snap, database)?, database, self.current_user())?;
                if self.publication_by_name(new_name)?.is_some() {
                    return Err(PgError::new(
                        SqlState::DUPLICATE_OBJECT,
                        format!("publication \"{new_name}\" already exists"),
                    ));
                }
                publication.name = new_name.clone();
            }
            AlterExt::Owner(owner) => self.set_publication_owner(&mut publication, *owner)?,
            AlterExt::SetSchema(_) => return Err(PgError::internal("publications have no schema")),
        }
        self.put_ext(ExtObject::Publication(publication))
    }

    /// `AlterPublicationOwner_internal`: unless a superuser makes the change, the current user owns it
    /// (checked by the caller) and may act as the new owner, the new owner may create in the
    /// database, and a publication of all tables or of schemas needs a superuser owner.
    pub(super) fn set_publication_owner(&mut self, publication: &mut Publication, owner: Oid) -> Result<()> {
        if publication.owner == owner {
            return Ok(());
        }
        // PG checks nothing here when a superuser makes the change.
        if !self.current_is_superuser_ext()? {
            let snap = self.snapshot()?;
            let database = self.session_database()?;
            let graph = RoleGraph::build(&snap, database)?;
            check_can_set_role(&snap, &graph, self.current_user(), owner)?;
            check_database_create(&snap, &graph, database, owner)?;
            let needs_superuser = if publication.all_tables {
                Some("FOR ALL TABLES")
            } else {
                (!self.publication_member_schemas(publication.oid)?.is_empty()).then_some("FOR TABLES IN SCHEMA")
            };
            if let Some(kind) = needs_superuser {
                if !self.is_superuser(owner)? {
                    return Err(PgError::new(
                        SqlState::INSUFFICIENT_PRIVILEGE,
                        format!("permission denied to change owner of publication \"{}\"", publication.name),
                    )
                    .with_hint(format!("The owner of a {kind} publication must be a superuser.")));
                }
            }
        }
        publication.owner = owner;
        Ok(())
    }

    /// DROP PUBLICATION [IF EXISTS] names [CASCADE | RESTRICT] (`DropPublication`).
    pub fn drop_publications(&mut self, if_exists: bool, names: &[String], cascade: bool) -> Result<()> {
        let mut targets = Vec::new();
        for name in names {
            match self.publication_by_name(name)? {
                Some(publication) => {
                    if !self.owns_publication(publication.owner)? {
                        return Err(errors::must_be_owner("publication", name));
                    }
                    targets.push(ObjectAddress::new(ObjClass::Publication, publication.oid));
                }
                None if if_exists => {
                    self.notice(PgError::notice(format!("publication \"{name}\" does not exist, skipping")));
                }
                None => return Err(does_not_exist(name)),
            }
        }
        if targets.is_empty() {
            return Ok(());
        }
        self.drop_objects(&targets, if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }
}

/// `check_publication_add_relation`.
fn check_publishable(snap: &crate::snapshot::CatalogSnapshot, rel: &Relation) -> Result<()> {
    let system = rel.oid < pgarbor_common::FIRST_NORMAL_OID
        || snap.namespace(rel.namespace).is_some_and(|n| n.name == "pg_catalog" || n.name == "pg_toast");
    let detail = match rel.kind {
        RelKind::Table | RelKind::PartitionedTable if system => "This operation is not supported for system tables.",
        RelKind::Table | RelKind::PartitionedTable => match rel.persistence {
            Persistence::Temp => "This operation is not supported for temporary tables.",
            Persistence::Unlogged => "This operation is not supported for unlogged tables.",
            Persistence::Permanent => return Ok(()),
        },
        RelKind::View => "This operation is not supported for views.",
        RelKind::MatView => "This operation is not supported for materialized views.",
        RelKind::ForeignTable => "This operation is not supported for foreign tables.",
        RelKind::Sequence => "This operation is not supported for sequences.",
        RelKind::CompositeType => "This operation is not supported for composite types.",
        RelKind::Index => "This operation is not supported for indexes.",
        RelKind::PartitionedIndex => "This operation is not supported for partitioned indexes.",
        RelKind::Toast => "This operation is not supported for TOAST tables.",
    };
    Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("cannot add relation \"{}\" to publication", rel.name))
        .with_detail(detail))
}

/// `pub_collist_validate`: the attribute numbers of a column list, in order.
fn column_list(rel: &Relation, names: &[String]) -> Result<Vec<i16>> {
    let mut list = Vec::with_capacity(names.len());
    for name in names {
        let system = ["tableoid", "cmax", "xmax", "cmin", "xmin", "ctid"].contains(&name.as_str());
        let column = rel.columns.iter().find(|c| !c.dropped && &c.name == name);
        let Some(column) = column else {
            if system {
                return Err(PgError::new(
                    SqlState::INVALID_COLUMN_REFERENCE,
                    format!("cannot use system column \"{name}\" in publication column list"),
                ));
            }
            return Err(errors::column_of_relation_does_not_exist(name, &rel.name));
        };
        if column.generated == Some(GeneratedKind::Virtual) {
            return Err(PgError::new(
                SqlState::INVALID_COLUMN_REFERENCE,
                format!("cannot use virtual generated column \"{name}\" in publication column list"),
            ));
        }
        if list.contains(&column.attnum) {
            return Err(PgError::new(
                SqlState::DUPLICATE_OBJECT,
                format!("duplicate column \"{name}\" in publication column list"),
            ));
        }
        list.push(column.attnum);
    }
    list.sort_unstable();
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opt(name: &str, value: Option<&str>) -> DefItem {
        DefItem { name: name.into(), value: value.map(|v| DefVal::Str(v.into())), pos: None, arg_pos: None }
    }

    #[test]
    fn no_options_means_nothing_given() {
        assert_eq!(parse_publication_options(&[]).unwrap(), GivenOptions::default());
    }

    #[test]
    fn publish_list_records_only_listed_actions() {
        let given = parse_publication_options(&[opt("publish", Some("Insert, UPDATE"))]).unwrap();
        assert_eq!(given.actions, Some([true, true, false, false]));
    }

    #[test]
    fn unknown_publish_action_is_a_syntax_error() {
        let e = parse_publication_options(&[opt("publish", Some("cluster, vacuum"))]).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(e.message, "unrecognized value for publication option \"publish\": \"cluster\"");
    }

    #[test]
    fn unknown_parameter_is_named() {
        let e = parse_publication_options(&[opt("foo", None)]).unwrap_err();
        assert_eq!(e.message, "unrecognized publication parameter: \"foo\"");
    }

    #[test]
    fn generated_columns_accept_none_and_stored_only() {
        let stored = parse_publication_options(&[opt("publish_generated_columns", Some("stored"))]).unwrap();
        assert_eq!(stored.generated_stored, Some(true));
        let e = parse_publication_options(&[opt("publish_generated_columns", None)]).unwrap_err();
        assert_eq!(e.message, "invalid value for publication parameter \"publish_generated_columns\": \"\"");
        assert_eq!(e.detail.as_deref(), Some("Valid values are \"none\" and \"stored\"."));
    }
}
