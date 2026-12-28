//! Tablespaces: CREATE, ALTER and DROP TABLESPACE and the placement of relations and databases
//! (amendment pgarbor-catalog-tablespaces). PG sources: `commands/tablespace.c`, `commands/tablecmds.c`
//! (`DefineRelation`, `ATPrepSetTableSpace`, `ATExecSetTableSpace`, `AlterTableMoveAll`),
//! `commands/dbcommands.c` (`movedb`).
//!
//! A PGArbor database is one file, so a tablespace is a catalog object and a relation only records its OID.
//! It is always an in-place tablespace (`allow_in_place_tablespaces = on`, `LOCATION ''`);
//! `create_tablespace` refuses a directory. Privileges, dependencies and the rules on where relations may go are PostgreSQL's.
//!
//! `Relation::tablespace` and `Index::tablespace` are `reltablespace`: 0 stands for the default tablespace of
//! the database, and that tablespace is never stored under its own OID.
use crate::acl::{aclnewowner, effective_acl, has_privilege, AclObject, RoleGraph};
use crate::builtin::GLOBAL_TABLESPACE;
use crate::data::CatalogData;
use crate::ddl::alter_column::{kind_plural, merge_tablespace_options};
use crate::ddl::schema::{check_can_set_role, is_reserved_name};
use crate::errors;
use crate::model::*;
use crate::snapshot::CatalogSnapshot;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};

/// `default_tablespace` and `temp_tablespaces` of the session that runs the statement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TablespaceSettings {
    pub default: String,
    pub temporary: Vec<String>,
    /// Which usable member of `temporary` the next temporary relation takes, modulo their number.
    pub next_temporary: u64,
}

/// CREATE TABLESPACE.
#[derive(Clone, Copy, Debug)]
pub struct NewTablespace<'a> {
    pub name: &'a str,
    pub owner: Option<&'a str>,
    pub location: &'a str,
    /// `allow_in_place_tablespaces`: an empty location is one.
    pub in_place: bool,
    /// `name=value` strings.
    pub options: &'a [String],
}

/// The relations `ALTER ... ALL IN TABLESPACE` moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MovedKind {
    Table,
    Index,
    MatView,
}

fn global_is_for_shared_relations() -> PgError {
    let e = "only shared relations can be placed in pg_global tablespace";
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, e)
}

fn find<'s>(snap: &'s CatalogSnapshot, name: &str) -> Result<&'s Tablespace> {
    snap.tablespace_by_name(name).ok_or_else(|| errors::tablespace_does_not_exist(name))
}

/// The checks PostgreSQL makes on the text of a location.
fn check_location(location: &str, in_place: bool) -> Result<()> {
    // Room for `/PG_18_202506291/<database>/<filenode>_<fork>.<segment>` within MAXPGPATH.
    const LONGEST: usize = 1024 - 54;
    if location.contains('\'') {
        return Err(PgError::new(SqlState::INVALID_NAME, "tablespace location cannot contain single quotes"));
    }
    if !in_place && !location.starts_with('/') {
        let e = "tablespace location must be an absolute path";
        return Err(PgError::new(SqlState::INVALID_OBJECT_DEFINITION, e));
    }
    if location.len() > LONGEST {
        let e = format!("tablespace location \"{location}\" is too long");
        return Err(PgError::new(SqlState::INVALID_OBJECT_DEFINITION, e));
    }
    Ok(())
}

/// 42501 unless `role` has CREATE on `space`.
fn require_create(graph: &RoleGraph, role: Oid, space: &Tablespace) -> Result<()> {
    let acl = effective_acl(AclObject::Tablespace, space.owner, space.acl.as_ref())?;
    if has_privilege(graph, role, space.owner, &acl, acl_mode::CREATE)? {
        return Ok(());
    }
    Err(errors::permission_denied_for("tablespace", &space.name))
}

/// Whether `data`, the catalog of one database, has a relation whose data is in the tablespace `space`.
/// TOAST tables are with their owners.
pub fn holds_relations_in(data: &CatalogData, space: Oid) -> bool {
    let partitioned = |i: &Index| data.relations.get(&i.table).is_some_and(|r| r.kind == RelKind::PartitionedTable);
    data.relations.values().any(|r| r.tablespace == space && r.kind != RelKind::PartitionedTable)
        || data.indexes.values().any(|i| i.tablespace == space && !partitioned(i))
        || data.ext.values().any(|o| matches!(o, ExtObject::BuiltinRelationAcl(a) if a.tablespace == Some(space)))
}

/// Partitioned tables and indexes that name the tablespace `space` for their partitions. They have no data
/// there; `pg_shdepend` keeps the tablespace for them.
pub fn partitioned_relations_in(data: &CatalogData, space: Oid) -> Vec<ObjectAddress> {
    let partitioned = |oid: Oid| data.relations.get(&oid).is_some_and(|r| r.kind == RelKind::PartitionedTable);
    let tables = data.relations.values().filter(|r| r.tablespace == space && partitioned(r.oid)).map(|r| r.oid);
    let indexes = data.indexes.values().filter(|i| i.tablespace == space && partitioned(i.table)).map(|i| i.oid);
    let mut oids: Vec<Oid> = tables.chain(indexes).collect();
    oids.sort_unstable();
    oids.into_iter().map(ObjectAddress::relation).collect()
}

impl CatalogSnapshot {
    /// Whether `role` may put a relation into `space` when it is connected to `database`.
    pub fn may_create_in_tablespace(&self, space: &Tablespace, database: Oid, role: Oid) -> Result<bool> {
        let graph = RoleGraph::build(self, database)?;
        let acl = effective_acl(AclObject::Tablespace, space.owner, space.acl.as_ref())?;
        has_privilege(&graph, role, space.owner, &acl, acl_mode::CREATE)
    }
}

impl crate::env::CatalogEnv {
    /// PG `check_temp_tablespaces`: what `SET temp_tablespaces` accepts. Every named tablespace exists and the
    /// user has CREATE on it, unless it is the default of the database.
    pub fn check_temp_tablespaces(&self, names: &[String]) -> Result<()> {
        let snap = self.snapshot();
        for name in names.iter().filter(|n| !n.is_empty()) {
            let space = find(snap, name)?;
            if space.oid != snap.default_tablespace_of(self.database()) {
                require_create(&RoleGraph::build(snap, self.database())?, self.current_user(), space)?;
            }
        }
        Ok(())
    }

    /// The same for a list as text (`set_config`).
    pub fn check_temp_tablespace_list(&self, value: &str) -> Result<()> {
        let names = crate::search_path::split_identifier_string(value).ok_or_else(|| {
            let e = format!("invalid value for parameter \"temp_tablespaces\": \"{value}\"");
            PgError::new(SqlState::INVALID_PARAMETER_VALUE, e).with_detail("List syntax is invalid.")
        })?;
        self.check_temp_tablespaces(&names)
    }
}

impl CatalogTxn<'_> {
    /// The tablespaces the session's settings name (see [`TablespaceSettings`]).
    pub fn with_tablespace_settings(mut self, settings: TablespaceSettings) -> Self {
        self.tablespaces = settings;
        self
    }

    /// CREATE TABLESPACE in PG `CreateTableSpace` order.
    // CONTRACT
    pub fn create_tablespace(&mut self, new: &NewTablespace<'_>) -> Result<Oid> {
        let snap = self.snapshot()?;
        if !snap.role(self.current_user()).is_some_and(|r| r.superuser) {
            return Err(errors::permission_denied_to(&format!("create tablespace \"{}\"", new.name))
                .with_hint("Must be superuser to create a tablespace."));
        }
        let owner = match new.owner {
            Some(name) => {
                let role = snap.role_by_name(name);
                role.ok_or_else(|| {
                    PgError::new(SqlState::UNDEFINED_OBJECT, format!("role \"{name}\" does not exist"))
                })?
                .oid
            }
            None => self.current_user(),
        };
        let in_place = new.in_place && new.location.is_empty();
        check_location(new.location, in_place)?;
        if is_reserved_name(new.name) {
            return Err(errors::reserved_tablespace_name(new.name));
        }
        if snap.tablespace_by_name(new.name).is_some() {
            return Err(errors::tablespace_already_exists(new.name));
        }
        let options = merge_tablespace_options(&[], new.options, &[])?;
        if !in_place {
            // `create_tablespace_directories` begins with the directory the user has to provide.
            if std::fs::metadata(new.location).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                return Err(PgError::new(SqlState::UNDEFINED_FILE, format!("directory \"{}\" does not exist", new.location)));
            }
            let what = "a tablespace in a directory of its own (a PGArbor database is a single file)";
            return Err(PgError::unimplemented("SQL-14", what)
                .with_hint("Set allow_in_place_tablespaces to on and use LOCATION ''."));
        }
        let oid = self.new_oid()?;
        let row = Tablespace { oid, name: new.name.to_string(), owner, acl: None, options };
        self.put(CatalogObject::Tablespace(row))?;
        self.record_created(ObjectAddress::new(ObjClass::Tablespace, oid));
        Ok(oid)
    }

    /// DROP TABLESPACE of an existing tablespace. `others` are the catalogs of the other databases: a
    /// tablespace that holds anything stays.
    // CONTRACT
    pub fn drop_tablespace(&mut self, name: &str, others: &[(Oid, CatalogData)]) -> Result<()> {
        let snap = self.snapshot()?;
        let space = find(&snap, name)?.oid;
        self.drop_tablespace_of(space, name, others)
    }

    /// [`Self::drop_tablespace`] of the tablespace `oid`, which the statement found as `name`: it stays the one that
    /// is dropped when another transaction renames it while this one waits (PG `DropTableSpace`).
    pub fn drop_tablespace_of(&mut self, oid: Oid, name: &str, others: &[(Oid, CatalogData)]) -> Result<()> {
        let snap = self.snapshot()?;
        let space = snap.tablespace(oid).ok_or_else(|| errors::tablespace_does_not_exist(name))?;
        let address = ObjectAddress::new(ObjClass::Tablespace, space.oid);
        self.require_owner(&address)?;
        if address.is_pinned() {
            return Err(errors::permission_denied_for("tablespace", name));
        }

        // Shared dependencies (PG `checkSharedDependencies`): this database's by name, the others' by number.
        let env = self.env()?;
        let mut lines = Vec::new();
        for user in partitioned_relations_in(self.data(), space.oid) {
            if let Some(user) = crate::describe::describe(&env, &user)? {
                lines.push(format!("tablespace for {user}"));
            }
        }
        for (database, data) in others {
            let users = partitioned_relations_in(data, space.oid).len();
            if users > 0 {
                let database = snap.database(*database).map_or("", |d| &d.name);
                lines.push(format!("{users} object{} in database {database}", if users == 1 { "" } else { "s" }));
            }
        }
        if !lines.is_empty() {
            let e = format!("tablespace \"{name}\" cannot be dropped because some objects depend on it");
            return Err(PgError::new(SqlState::DEPENDENT_OBJECTS_STILL_EXIST, e).with_detail(lines.join("\n")));
        }

        let is_default = snap.indexes().databases.values().any(|d| d.tablespace == space.oid);
        let holds = |data: &CatalogData| holds_relations_in(data, space.oid);
        if is_default || holds(self.data()) || others.iter().any(|(_, data)| holds(data)) {
            let e = format!("tablespace \"{name}\" is not empty");
            return Err(PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, e));
        }
        self.clear_descriptions(ObjClass::Tablespace.classid(), space.oid)?;
        self.remove(ObjKind::Tablespace, space.oid)?;
        self.record_dropped(address);
        Ok(())
    }

    /// ALTER TABLESPACE RENAME.
    // CONTRACT
    pub fn rename_tablespace(&mut self, name: &str, new_name: &str) -> Result<()> {
        let snap = self.snapshot()?;
        let space = find(&snap, name)?;
        let graph = RoleGraph::build(&snap, self.env.database())?;
        // PostgreSQL words this one as a missing privilege.
        if !graph.has_privs_of_role(self.current_user(), space.owner)? {
            return Err(errors::permission_denied_for("tablespace", name));
        }
        if is_reserved_name(new_name) {
            return Err(errors::reserved_tablespace_name(new_name));
        }
        if snap.tablespace_by_name(new_name).is_some() {
            return Err(errors::tablespace_already_exists(new_name));
        }
        self.update_tablespace(space.oid, |t| {
            t.name = new_name.to_string();
            Ok(())
        })
    }

    /// ALTER TABLESPACE OWNER.
    pub(crate) fn alter_tablespace_owner(&mut self, oid: Oid, new_owner: Oid) -> Result<()> {
        let snap = self.snapshot()?;
        let space = snap.tablespace(oid).ok_or_else(|| errors::cache_lookup_failed("tablespace", oid))?;
        let old_owner = space.owner;
        if old_owner == new_owner {
            return Ok(());
        }
        self.require_owner(&ObjectAddress::new(ObjClass::Tablespace, oid))?;
        let graph = RoleGraph::build(&snap, self.env.database())?;
        check_can_set_role(&snap, &graph, self.current_user(), new_owner)?;
        self.update_tablespace(oid, |t| {
            t.acl = t.acl.take().map(|acl| aclnewowner(&acl, old_owner, new_owner)).transpose()?;
            t.owner = new_owner;
            Ok(())
        })
    }

    /// ALTER TABLESPACE SET (..) and RESET (..).
    // CONTRACT
    pub fn alter_tablespace_options(&mut self, name: &str, set: &[String], reset: &[String]) -> Result<()> {
        let snap = self.snapshot()?;
        let oid = find(&snap, name)?.oid;
        self.require_owner(&ObjectAddress::new(ObjClass::Tablespace, oid))?;
        self.update_tablespace(oid, |t| {
            t.options = merge_tablespace_options(&t.options, set, reset)?;
            Ok(())
        })
    }

    /// Modify a tablespace. A built-in one gets a row of its own with the first change.
    pub fn update_tablespace(&mut self, oid: Oid, f: impl FnOnce(&mut Tablespace) -> Result<()>) -> Result<()> {
        let mut row = match self.data.tablespaces.get(&oid) {
            Some(t) => t.clone(),
            None => {
                let snap = self.snapshot()?;
                snap.tablespace(oid).cloned().ok_or_else(|| errors::cache_lookup_failed("tablespace", oid))?
            }
        };
        f(&mut row)?;
        self.put(CatalogObject::Tablespace(row))
    }

    /// `reltablespace` of a new relation (PG `DefineRelation`, `DefineIndex`, `GetDefaultTablespace`): the
    /// written tablespace, that of the partitioned relation it is a partition of (0 none), or what the
    /// settings say. `partitioned` is for relations without data.
    pub(crate) fn place_relation(
        &mut self,
        written: Option<&str>,
        inherited: Oid,
        persistence: Persistence,
        partitioned: bool,
    ) -> Result<Oid> {
        let snap = self.snapshot()?;
        let home = snap.default_tablespace_of(self.env.database());
        let space = match written {
            Some(name) => find(&snap, name)?.oid,
            None if inherited != 0 => inherited,
            None if persistence == Persistence::Temp => self.next_temporary_tablespace(&snap, home)?,
            // A tablespace dropped after SET counts as none.
            None => snap.tablespace_by_name(&self.tablespaces.default).map_or(0, |t| t.oid),
        };
        if space == home && partitioned {
            let e = "cannot specify default tablespace for partitioned relations";
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, e));
        }
        self.enter_tablespace(&snap, space)
    }

    /// `reltablespace` for a relation that goes to `space`, which the current user must have CREATE on
    /// unless it is the database's default. Once this returns no other session can drop `space`.
    fn enter_tablespace(&mut self, snap: &CatalogSnapshot, space: Oid) -> Result<Oid> {
        if space == 0 || space == snap.default_tablespace_of(self.env.database()) {
            return Ok(0);
        }
        let graph = RoleGraph::build(snap, self.env.database())?;
        let row = snap.tablespace(space).ok_or_else(|| errors::cache_lookup_failed("tablespace", space))?;
        require_create(&graph, self.current_user(), row)?;
        if space == GLOBAL_TABLESPACE {
            return Err(global_is_for_shared_relations());
        }
        self.store.lock_shared()?;
        Ok(space)
    }

    /// PG `GetNextTempTableSpace`. Members of the list that are gone or not open to the user are passed over.
    fn next_temporary_tablespace(&mut self, snap: &CatalogSnapshot, home: Oid) -> Result<Oid> {
        if self.tablespaces.temporary.is_empty() {
            return Ok(0);
        }
        let graph = RoleGraph::build(snap, self.env.database())?;
        let mut usable = Vec::new();
        for name in &self.tablespaces.temporary {
            // An empty name stands for the default of the database.
            if name.is_empty() {
                usable.push(0);
                continue;
            }
            match snap.tablespace_by_name(name) {
                Some(t) if t.oid == home => usable.push(0),
                Some(t) if require_create(&graph, self.current_user(), t).is_ok() => usable.push(t.oid),
                _ => {}
            }
        }
        if usable.is_empty() {
            return Ok(0);
        }
        let turn = self.tablespaces.next_temporary;
        self.tablespaces.next_temporary = turn.wrapping_add(1);
        Ok(usable[(turn % usable.len() as u64) as usize])
    }

    /// The tablespace of ALTER ... SET TABLESPACE and REINDEX (TABLESPACE ..): it exists and the user has
    /// CREATE on it unless it is the default of the database (PG `ATPrepSetTableSpace`, `ExecReindex`).
    // CONTRACT
    pub fn target_tablespace(&mut self, name: &str) -> Result<Oid> {
        let snap = self.snapshot()?;
        let space = find(&snap, name)?;
        if space.oid != snap.default_tablespace_of(self.env.database()) {
            let graph = RoleGraph::build(&snap, self.env.database())?;
            require_create(&graph, self.current_user(), space)?;
        }
        Ok(space.oid)
    }

    /// ALTER TABLE, INDEX or MATERIALIZED VIEW `relation` SET TABLESPACE `name`.
    // CONTRACT
    pub fn alter_relation_tablespace(&mut self, relation: Oid, name: &str) -> Result<()> {
        use RelKind::{Index, MatView, PartitionedIndex, PartitionedTable, Table};
        let snap = self.snapshot()?;
        let shown = snap.class_identity(relation).map(|(_, name, kind)| (name.to_string(), kind));
        let (shown, kind) = shown.ok_or_else(|| errors::cache_lookup_failed("relation", relation))?;
        if !matches!(kind, Table | PartitionedTable | MatView | Index | PartitionedIndex) {
            return Err(errors::alter_action_not_supported("SET TABLESPACE", &shown, kind_plural(kind)));
        }
        self.require_owner(&ObjectAddress::relation(relation))?;
        if self.is_system_class(relation) && !self.is_information_schema_table(relation) {
            return Err(errors::system_catalog_permission(&shown));
        }
        let space = self.target_tablespace(name)?;
        self.set_relation_tablespace(relation, space)
    }

    /// Move a table, materialized view or index to the tablespace `space` of
    /// [`CatalogTxn::target_tablespace`]. A TOAST table goes with its owner, indexes stay.
    // CONTRACT
    pub fn set_relation_tablespace(&mut self, relation: Oid, space: Oid) -> Result<()> {
        let snap = self.snapshot()?;
        let home = snap.default_tablespace_of(self.env.database());
        let new = if space == home { 0 } else { space };
        let index = self.data.indexes.get(&relation).map(|i| i.tablespace);
        let table = self.data.relations.get(&relation).map(|r| r.tablespace);
        let builtin = index.is_none() && table.is_none() && self.is_information_schema_table(relation);
        let old = match index.or(table) {
            Some(old) => old,
            None if builtin => snap.relation(relation).map_or(0, |r| r.tablespace),
            None => {
                let name = snap.class_identity(relation).map(|(_, name, _)| name.to_string());
                let name = name.ok_or_else(|| errors::cache_lookup_failed("relation", relation))?;
                let e = format!("cannot move system relation \"{name}\"");
                return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, e));
            }
        };
        if old == new {
            return Ok(());
        }
        if new == GLOBAL_TABLESPACE {
            return Err(global_is_for_shared_relations());
        }
        if new != 0 {
            self.store.lock_shared()?;
        }
        if builtin {
            // A built-in table keeps its rows in the build; only its tablespace is recorded, with the ACL row.
            return self.update_relation_acl(relation, |r| {
                r.tablespace = new;
                Ok(())
            });
        }
        if index.is_some() {
            self.update_index(relation, |i| {
                i.tablespace = new;
                Ok(())
            })?;
        } else {
            self.update_relation(relation, |r| {
                r.tablespace = new;
                Ok(())
            })?;
        }
        // PG `ATExecSetTableSpace` copies the storage into a new file in the new tablespace.
        self.new_filenode(relation)
    }

    /// A built-in table of information_schema: PG does not treat it as a system catalog for moves.
    fn is_information_schema_table(&self, oid: Oid) -> bool {
        crate::builtin::builtin_relation(oid).is_some_and(|r| r.namespace == crate::builtin::INFORMATION_SCHEMA_NAMESPACE && r.kind == RelKind::Table)
    }

    /// The relations `ALTER ... ALL IN TABLESPACE from [OWNED BY owners] SET TABLESPACE to` moves, by OID,
    /// and the target (PG `AlterTableMoveAll`). `None` when both names mean the same tablespace.
    // CONTRACT
    pub fn relations_to_move(
        &mut self,
        kind: MovedKind,
        from: &str,
        owners: &[Oid],
        to: &str,
    ) -> Result<Option<(Vec<Oid>, Oid)>> {
        let snap = self.snapshot()?;
        let (source, target) = (find(&snap, from)?, find(&snap, to)?);
        if source.oid == GLOBAL_TABLESPACE || target.oid == GLOBAL_TABLESPACE {
            let e = "cannot move relations in to or out of pg_global tablespace";
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, e));
        }
        self.target_tablespace(to)?;
        if source.oid == target.oid {
            return Ok(None);
        }
        let home = snap.default_tablespace_of(self.env.database());
        let stored = if source.oid == home { 0 } else { source.oid };
        let mut found: Vec<Oid> = match kind {
            MovedKind::Index => {
                let all = self.data.indexes.values().filter(|i| i.tablespace == stored && i.persistence != Persistence::Temp);
                all.filter(|i| owners.is_empty() || owners.contains(&i.owner)).map(|i| i.oid).collect()
            }
            MovedKind::Table | MovedKind::MatView => {
                let wanted = |k: RelKind| match kind {
                    MovedKind::MatView => k == RelKind::MatView,
                    _ => matches!(k, RelKind::Table | RelKind::PartitionedTable),
                };
                let all = self.data.relations.values().filter(|r| wanted(r.kind) && r.tablespace == stored);
                all.filter(|r| r.persistence != Persistence::Temp && (owners.is_empty() || owners.contains(&r.owner)))
                    .map(|r| r.oid)
                    .collect()
            }
        };
        // PG `AlterTableMoveAll` skips pg_catalog but not information_schema, whose tables are ordinary tables.
        if kind == MovedKind::Table {
            for b in crate::builtin::builtin_relations().iter().filter(|r| r.namespace == crate::builtin::INFORMATION_SCHEMA_NAMESPACE && r.kind == RelKind::Table) {
                let here = snap.relation(b.oid).is_some_and(|r| r.tablespace == stored);
                if here && (owners.is_empty() || owners.contains(&b.owner)) {
                    found.push(b.oid);
                }
            }
        }
        found.sort_unstable();
        for oid in &found {
            self.require_owner(&ObjectAddress::relation(*oid))?;
        }
        if found.is_empty() {
            let shown = if stored == 0 { "(database default)" } else { from };
            let mut e = PgError::notice(format!("no matching relations in tablespace \"{shown}\" found"));
            e.sqlstate = SqlState(*b"P0002");
            self.notice(e);
        }
        Ok(Some((found, target.oid)))
    }

    /// The checks CREATE DATABASE and ALTER DATABASE SET TABLESPACE share: the tablespace exists, the user
    /// has CREATE on it and it is not `pg_global`.
    pub(crate) fn database_tablespace(&mut self, graph: &RoleGraph, name: &str) -> Result<Oid> {
        let snap = self.snapshot()?;
        let space = find(&snap, name)?;
        require_create(graph, self.current_user(), space)?;
        if space.oid == GLOBAL_TABLESPACE {
            let e = "pg_global cannot be used as default tablespace";
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, e));
        }
        Ok(space.oid)
    }
}
