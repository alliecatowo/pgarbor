//! The commands that `pg_event_trigger_ddl_commands()` lists for one statement (PG
//! `EventTriggerCollect*`, called all over `ProcessUtilitySlow`).
//!
//! PostgreSQL turns a statement into parts, some of which run as commands of their own, and each part
//! reports the object it worked on. The statement and the rows it wrote tell the same here.

use pgarbor_catalog::ddl::ext_run::resolve_ext_object;
use pgarbor_catalog::ddl::ext_spec::{ExtDdl, ExtObjRef};
use pgarbor_catalog::ddl::foreign::{ForeignDdl, ForeignKind};
use pgarbor_catalog::ddl::spec::{ConstraintSpecKind, CreateTableSpec, LikeComment, LikeObject, LikeObjectSource};
use pgarbor_catalog::acl::AclObject;
use pgarbor_catalog::model::{ObjClass, ObjectAddress};
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::{CatalogEnv, CatalogSnapshot};
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::stmt::{
    AlterAction, AlterRelKeyword, AlterTableCmd, BoundAlterTable, BoundStatement, MaintenanceKind, PolicyStmt,
    RuleStmt, TriggerCommand,
};

/// One row of the listing.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Command {
    Object { addr: ObjectAddress, tag: String },
    LargeObject { oid: Oid, tag: String },
    /// GRANT and REVOKE name no object, only the kind they were written for.
    Privileges { revoke: bool, objects: &'static str },
    DefaultPrivileges { objects: &'static str },
}

/// What the statement did to the catalog, in order.
#[derive(Clone, Debug, Default)]
pub(crate) struct Changes {
    pub created: Vec<ObjectAddress>,
    /// Every row written, those of `created` included.
    pub written: Vec<ObjectAddress>,
    /// Objects on which DROP OWNED revoked the privileges of a role.
    pub revoked: Vec<ObjectAddress>,
}

impl Changes {
    fn created(&self, class: ObjClass) -> Option<ObjectAddress> {
        self.created.iter().find(|a| a.class == class && a.sub_id == 0).copied()
    }

    /// The object of `class` that the statement created or, with OR REPLACE and ALTER, wrote.
    fn made(&self, class: ObjClass) -> Option<ObjectAddress> {
        self.created(class).or_else(|| self.written.iter().find(|a| a.class == class && a.sub_id == 0).copied())
    }
}

/// The commands of `stmt`, which ran under `tag` and took the catalog from `before` to `after`. `None`
/// for a statement whose commands are not known here.
pub(crate) fn of_statement(
    stmt: &BoundStatement,
    tag: &str,
    changes: &Changes,
    before: &CatalogEnv,
    after: &CatalogEnv,
) -> Result<Option<Vec<Command>>> {
    use BoundStatement as S;
    let snap = after.snapshot();
    let object = |addr: ObjectAddress| Command::Object { addr, tag: tag.to_string() };
    let one = |addr: Option<ObjectAddress>| Some(addr.map(object).into_iter().collect::<Vec<_>>());
    Ok(match stmt {
        // A skipped statement (IF [NOT] EXISTS) did nothing.
        S::Noop { .. } => Some(Vec::new()),
        S::CreateSchema { .. } => one(changes.created(ObjClass::Namespace)),
        S::CreateTable(spec) => create_table(spec, tag, changes, snap),
        S::CreateTableAs(_) => one(changes.created.iter().find(|a| is_table(snap, a)).copied()),
        S::CreateIndex(spec) => one(changes.created.iter().find(|a| index_table(snap, a) == Some(spec.table)).copied()),
        S::CreateView(v) => match changes.created.iter().find(|a| is_table(snap, a)) {
            Some(view) => one(Some(*view)),
            None if v.spec.materialized => Some(Vec::new()),
            // Replacing a view alters it too, even if its options and columns stay.
            None => snap.class_in_namespace(v.spec.namespace, &v.spec.name).map(|class| {
                let view = ObjectAddress::relation(class_oid(class));
                vec![object(view), object(view)]
            }),
        },
        S::CreateSequence(_) => one(changes.created(ObjClass::Relation)),
        S::CreateEnum(_) | S::CreateDomain(_) => one(changes.created(ObjClass::Type)),
        S::CreateComposite(_) => {
            let rel = changes.created(ObjClass::Relation).and_then(|a| snap.relation(a.oid));
            one(rel.map(|r| ObjectAddress::type_(r.rowtype)))
        }
        S::CreateFunction(_) => one(changes.made(ObjClass::Proc)),
        S::Trigger(t) => match t {
            TriggerCommand::Create(spec) => one(trigger(snap, spec.trigger.relation, &spec.trigger.name)),
            TriggerCommand::Rename { relation, new_name, .. } => one(trigger(snap, *relation, new_name)),
            TriggerCommand::Drop { .. } => Some(Vec::new()),
        },
        S::Policy(p) => match &**p {
            PolicyStmt::Create(spec) => one(policy(snap, spec.table, &spec.name)),
            PolicyStmt::Alter { table, name, .. } => one(policy(snap, *table, name)),
            PolicyStmt::Rename { table, new_name, .. } => one(policy(snap, *table, new_name)),
            PolicyStmt::Drop { .. } => Some(Vec::new()),
        },
        S::Rule(r) => match &**r {
            RuleStmt::Create { table, rule, .. } => one(rule_address(snap, *table, &rule.name)),
            RuleStmt::Rename { table, new_name, .. } => one(rule_address(snap, *table, new_name)),
            RuleStmt::Drop { .. } => Some(Vec::new()),
            // The rule of a view has no row of its own here.
            RuleStmt::ReplaceViewQuery { .. } => None,
        },
        S::AlterTable(alter) => alter_table(alter, tag, changes, before, after),
        S::Alter(action) => alter_object(action, before, after).map(|addr| vec![object(addr)]),
        S::Comment { addr, .. } => one(Some(*addr)),
        S::LargeObject { oid, .. } => Some(vec![Command::LargeObject { oid: *oid, tag: tag.to_string() }]),
        S::Grant { revoke, objects, .. } => Some(vec![Command::Privileges { revoke: *revoke, objects }]),
        S::AlterDefaultPrivileges(spec) => {
            default_privileges(spec.kind).map(|objects| vec![Command::DefaultPrivileges { objects }])
        }
        S::RefreshMatView { view, .. } => one(Some(ObjectAddress::relation(*view))),
        S::Maintenance { kind, targets, .. } => reindex(*kind, targets, before, after)
            .map(|indexes| indexes.into_iter().map(|i| object(ObjectAddress::relation(i))).collect()),
        S::DropOwned { .. } => Some(
            changes
                .revoked
                .iter()
                .filter_map(|a| revoked_kind(a.class))
                .map(|objects| Command::Privileges { revoke: true, objects })
                .collect(),
        ),
        S::Ext(ext) => extensibility(ext, tag, changes, before, after)?,
        S::Drop(_) => Some(Vec::new()),
        _ => None,
    })
}

fn class_oid(class: ClassRef) -> Oid {
    match class {
        ClassRef::Relation(o) | ClassRef::Index(o) | ClassRef::Sequence(o) | ClassRef::SystemIndex(o) => o,
    }
}

/// A table, view, materialized view or foreign table: not an index or sequence.
fn is_table(snap: &CatalogSnapshot, addr: &ObjectAddress) -> bool {
    addr.class == ObjClass::Relation && addr.sub_id == 0 && snap.relation(addr.oid).is_some()
}

/// The table of an index that the statement asked for: not one that came with a partition's parent.
fn index_table(snap: &CatalogSnapshot, addr: &ObjectAddress) -> Option<Oid> {
    if addr.class != ObjClass::Relation || addr.sub_id != 0 {
        return None;
    }
    snap.index(addr.oid).filter(|i| i.parent == 0).map(|i| i.table)
}

fn trigger(snap: &CatalogSnapshot, relation: Oid, name: &str) -> Option<ObjectAddress> {
    snap.triggers_of(relation).find(|t| t.name == name).map(|t| ObjectAddress::new(ObjClass::Trigger, t.oid))
}

fn policy(snap: &CatalogSnapshot, table: Oid, name: &str) -> Option<ObjectAddress> {
    let found = snap.relation(table)?.policies.iter().find(|p| p.name == name)?;
    Some(ObjectAddress::new(ObjClass::Policy, found.oid))
}

fn rule_address(snap: &CatalogSnapshot, table: Oid, name: &str) -> Option<ObjectAddress> {
    let found = snap.relation(table)?.rules.iter().find(|r| r.name == name)?;
    Some(ObjectAddress::new(ObjClass::Rewrite, found.oid))
}

/// The commands of an ALTER TABLE that PostgreSQL has completed when it rewrites the tables: all but the
/// last one on the table itself and what comes after that.
pub(crate) fn before_rewrite(mut commands: Vec<Command>, alter: &BoundAlterTable) -> Vec<Command> {
    let table = ObjectAddress::relation(alter.relation);
    let last = commands.iter().rposition(|c| matches!(c, Command::Object { addr, .. } if *addr == table));
    commands.truncate(last.unwrap_or(0));
    commands
}

/// The sequence that belongs to column `name` of `table`, if the statement created it.
fn created_sequence(snap: &CatalogSnapshot, changes: &Changes, table: Oid, name: &str) -> Option<ObjectAddress> {
    let attnum = snap.relation(table)?.column_by_name(name)?.attnum;
    let owned = snap.sequences_owned_by(table, attnum);
    changes.created.iter().find(|a| a.class == ObjClass::Relation && owned.iter().any(|s| s.oid == a.oid)).copied()
}

/// PG `transformCreateStmt`: sequences, the table, its indexes, what each LIKE clause copies, all
/// foreign keys together, and last the ownership of the sequences and the comments of copied columns.
fn create_table(spec: &CreateTableSpec, tag: &str, changes: &Changes, snap: &CatalogSnapshot) -> Option<Vec<Command>> {
    let Some(table) = changes.created.iter().find(|a| is_table(snap, a)).copied() else {
        return Some(Vec::new());
    };
    let command = |addr: ObjectAddress, tag: &str| Command::Object { addr, tag: tag.to_string() };
    let position = |name: &str| spec.columns.iter().position(|c| c.name == name);
    let sequences: Vec<(usize, ObjectAddress)> = spec
        .columns
        .iter()
        .enumerate()
        .filter_map(|(i, c)| Some((i, created_sequence(snap, changes, table.oid, &c.name)?)))
        .collect();
    let mut out: Vec<Command> = sequences.iter().map(|(_, s)| command(*s, "CREATE SEQUENCE")).collect();
    out.push(command(table, tag));

    let is_check = |object: &LikeObject| {
        matches!(&object.source, LikeObjectSource::Constraint(c) if matches!(c.kind, ConstraintSpecKind::Check { .. }))
    };
    let extra = &spec.extra;
    let copied = extra.like_objects.iter().filter(|o| !is_check(o)).count();
    let indexes: Vec<ObjectAddress> =
        changes.created.iter().filter(|a| index_table(snap, a) == Some(table.oid)).copied().collect();
    let (own, liked) = indexes.split_at(indexes.len().checked_sub(copied)?);
    out.extend(own.iter().map(|i| command(*i, "CREATE INDEX")));
    let mut liked = liked.iter();
    let mut objects = extra.like_objects.as_slice();
    for clause in &extra.like_clauses {
        let (mine, rest) = objects.split_at_checked(clause.objects)?;
        objects = rest;
        let (checks, others): (Vec<&LikeObject>, Vec<&LikeObject>) = mine.iter().partition(|o| is_check(o));
        if clause.expressions || !checks.is_empty() {
            out.push(command(table, "ALTER TABLE"));
        }
        for check in checks.iter().filter(|c| c.comment.is_some()) {
            let LikeObjectSource::Constraint(c) = &check.source else { continue };
            out.push(command(constraint(snap, table.oid, c.name.as_deref()?)?, "COMMENT"));
        }
        out.extend(liked.by_ref().take(others.len()).map(|i| command(*i, "CREATE INDEX")));
    }
    if spec.constraints.iter().any(|c| matches!(c.kind, ConstraintSpecKind::ForeignKey { .. })) {
        out.push(command(table, "ALTER TABLE"));
    }

    // In the order of the columns; the comments of NOT NULL constraints follow the columns of their clause.
    let rel = snap.relation(table.oid)?;
    let mut last: Vec<(usize, u8, Command)> =
        sequences.iter().map(|(i, s)| (*i, 0, command(*s, "ALTER SEQUENCE"))).collect();
    for comment in &extra.comments {
        last.push(match comment {
            LikeComment::Column { name, .. } => {
                let attnum = rel.column_by_name(name)?.attnum;
                (position(name)?, 1, command(ObjectAddress::column(table.oid, attnum), "COMMENT"))
            }
            LikeComment::Constraint { name, .. } => {
                let addr = constraint(snap, table.oid, name)?;
                let column = snap.constraint(addr.oid)?.columns.first().and_then(|a| rel.column(*a))?;
                let column = position(&column.name)?;
                let clause = extra.like_clauses.iter().find(|c| column < c.columns_end)?;
                (clause.columns_end - 1, 2, command(addr, "COMMENT"))
            }
        });
    }
    last.sort_by_key(|(column, kind, _)| (*column, *kind));
    out.extend(last.into_iter().map(|(_, _, c)| c));
    Some(out)
}

fn constraint(snap: &CatalogSnapshot, table: Oid, name: &str) -> Option<ObjectAddress> {
    snap.constraints_of(table).into_iter().find(|c| c.name == name).map(|c| ObjectAddress::constraint(c.oid))
}

/// When a sub-command runs relative to the others (PG `AT_PASS_*`), and whether it is queued behind the
/// ones that are in its pass from the start.
fn pass(cmd: &AlterTableCmd) -> (u8, bool) {
    use AlterTableCmd as C;
    match cmd {
        C::DropColumn { .. } | C::DropConstraint { .. } | C::DropNotNull { .. } | C::DropIdentity { .. }
        | C::DropExpression { .. } | C::SetDefault { expr: None, .. } => (0, false),
        C::AlterColumnType { .. } => (1, false),
        C::AddColumn { .. } => (2, false),
        C::SetExpression { .. } => (3, false),
        C::SetNotNull { .. } => (7, false),
        C::AddConstraint(c) => match c.kind {
            ConstraintSpecKind::Check { .. } | ConstraintSpecKind::ForeignKey { .. } => (10, true),
            _ => (8, false),
        },
        C::SetDefault { .. } | C::AddIdentity { .. } => (10, false),
        C::OnTypedTable { cmd, .. } => pass(cmd),
        _ => (11, false),
    }
}

/// PG `AlterTable`: one command for the sub-commands, broken up where a sub-command needs a sequence
/// created or altered first; the new sequences of new columns are given to them at the end.
fn alter_table(
    alter: &BoundAlterTable,
    tag: &str,
    changes: &Changes,
    before: &CatalogEnv,
    after: &CatalogEnv,
) -> Option<Vec<Command>> {
    let table = alter.relation;
    let snap = after.snapshot();
    let command = |addr: ObjectAddress, tag: &str| Command::Object { addr, tag: tag.to_string() };
    match alter.commands.as_slice() {
        [AlterTableCmd::RenameColumn { new, .. }] => {
            let attnum = snap.relation(table)?.column_by_name(new)?.attnum;
            return Some(vec![command(ObjectAddress::column(table, attnum), tag)]);
        }
        [AlterTableCmd::RenameConstraint { new, .. }] => return Some(vec![command(constraint(snap, table, new)?, tag)]),
        _ => {}
    }
    let whole = || command(ObjectAddress::relation(table), tag);
    let identity = |env: &CatalogEnv, column: &str| {
        let snap = env.snapshot();
        let attnum = snap.relation(table)?.column_by_name(column)?.attnum;
        snap.sequences_owned_by(table, attnum).into_iter().find(|s| s.identity).map(|s| ObjectAddress::relation(s.oid))
    };
    let mut out = Vec::new();
    // The sequence of an identity column takes the new type before anything else happens.
    for cmd in &alter.commands {
        if let AlterTableCmd::AlterColumnType { column, .. } = cmd {
            out.extend(identity(before, column).map(|s| command(s, "ALTER SEQUENCE")));
        }
    }
    let mut commands: Vec<&AlterTableCmd> = alter.commands.iter().collect();
    commands.sort_by_key(|cmd| pass(cmd));
    let mut pending = false;
    let mut owned = Vec::new();
    for cmd in commands {
        let first: Vec<Command> = match cmd {
            AlterTableCmd::AddColumn { spec, .. } if spec.serial.is_some() || spec.identity.is_some() => {
                let sequence = created_sequence(snap, changes, table, &spec.name);
                owned.extend(sequence.map(|s| command(s, "ALTER SEQUENCE")));
                sequence.map(|s| command(s, "CREATE SEQUENCE")).into_iter().collect()
            }
            AlterTableCmd::AddIdentity { column, .. } => created_sequence(snap, changes, table, column)
                .map(|s| vec![command(s, "CREATE SEQUENCE"), command(s, "ALTER SEQUENCE")])
                .unwrap_or_default(),
            AlterTableCmd::SetIdentity { column, .. } => {
                identity(after, column).map(|s| command(s, "ALTER SEQUENCE")).into_iter().collect()
            }
            _ => Vec::new(),
        };
        if !first.is_empty() && pending {
            out.push(whole());
        }
        out.extend(first);
        pending = true;
    }
    if pending {
        out.push(whole());
    }
    out.extend(owned);
    Some(out)
}

/// The object of a single-object ALTER.
fn alter_object(action: &AlterAction, before: &CatalogEnv, after: &CatalogEnv) -> Option<ObjectAddress> {
    use AlterAction as A;
    let snap = after.snapshot();
    let schema = |env: &CatalogEnv, name: &str| env.explicit_namespace(name).map(ObjectAddress::namespace);
    Some(match action {
        A::RenameRelation { rel, keyword, .. }
        | A::SetRelationSchema { rel, keyword, .. }
        | A::RelationOwner { rel, keyword, .. } => match keyword {
            AlterRelKeyword::Type => ObjectAddress::type_(snap.relation(*rel)?.rowtype),
            _ => ObjectAddress::relation(*rel),
        },
        A::IndexOptions { index: oid, .. }
        | A::IndexStatistics { index: oid, .. }
        | A::ViewOptions { view: oid, .. }
        | A::Sequence { sequence: oid, .. } => ObjectAddress::relation(*oid),
        A::RenameSchema { old, .. } => schema(before, old)?,
        A::SchemaOwner { name, .. } => schema(after, name)?,
        A::RenameType { ty, .. }
        | A::SetTypeSchema { ty, .. }
        | A::SetDomainSchema { ty, .. }
        | A::TypeOwner { ty, .. }
        | A::AddEnumValue { ty, .. }
        | A::RenameEnumValue { ty, .. }
        | A::DomainDefault { domain: ty, .. }
        | A::DomainNotNull { domain: ty, .. }
        | A::AddDomainConstraint { domain: ty, .. }
        | A::DropDomainConstraint { domain: ty, .. }
        | A::ValidateDomainConstraint { domain: ty, .. } => ObjectAddress::type_(*ty),
        A::RenameDomainConstraint { domain, new, .. } => {
            let found = snap.data().constraints.values().find(|c| c.domain == *domain && c.name == *new)?;
            ObjectAddress::constraint(found.oid)
        }
        A::FunctionAttrs { func, .. }
        | A::FunctionExtension { func, .. }
        | A::RenameFunction { func, .. }
        | A::SetFunctionSchema { func, .. }
        | A::FunctionOwner { func, .. } => ObjectAddress::proc(*func),
        // Roles and databases fire no event triggers.
        _ => return None,
    })
}

/// PG `stringify_adefprivs_objtype`.
fn default_privileges(kind: AclObject) -> Option<&'static str> {
    Some(match kind {
        AclObject::Table => "TABLES",
        AclObject::Sequence => "SEQUENCES",
        AclObject::Function => "FUNCTIONS",
        AclObject::Type => "TYPES",
        AclObject::Schema => "SCHEMAS",
        AclObject::LargeObject => "LARGE OBJECTS",
        _ => return None,
    })
}

/// The kind DROP OWNED revokes under (PG `RemoveRoleFromObjectACL`); shared objects are not listed.
fn revoked_kind(class: ObjClass) -> Option<&'static str> {
    Some(match class {
        ObjClass::Relation => "TABLE",
        ObjClass::Type => "TYPE",
        ObjClass::Proc => "ROUTINE",
        ObjClass::Language => "LANGUAGE",
        ObjClass::Namespace => "SCHEMA",
        ObjClass::ForeignDataWrapper => "FOREIGN DATA WRAPPER",
        ObjClass::ForeignServer => "FOREIGN SERVER",
        _ => return None,
    })
}

/// The rebuilt indexes. `None` for REINDEX DATABASE and SYSTEM, which also rebuild those of the system
/// catalogs in PostgreSQL.
fn reindex(kind: MaintenanceKind, targets: &[Oid], before: &CatalogEnv, after: &CatalogEnv) -> Option<Vec<Oid>> {
    let concurrently = match kind {
        MaintenanceKind::Reindex | MaintenanceKind::ReindexMultiple(_) => false,
        MaintenanceKind::ReindexConcurrently { .. } => true,
        MaintenanceKind::ReindexEmptySchema { .. } => return Some(Vec::new()),
        // ReindexNotOwner ends in its error: it completes no command to list.
        MaintenanceKind::Cluster { .. } | MaintenanceKind::Checkpoint | MaintenanceKind::ReindexNotOwner { .. } => return None,
    };
    if targets.is_empty() {
        return None;
    }
    let snap = after.snapshot();
    let of_table = |table: Oid| {
        let own = snap.indexes_of(table).into_iter().map(|i| i.oid);
        let toast = snap.relation(table).and_then(|r| r.toast_objects()).map(|(_, index)| index.oid);
        // The two forms take the TOAST table at different ends.
        if concurrently { own.chain(toast).collect::<Vec<_>>() } else { toast.into_iter().chain(own).collect() }
    };
    let mut out = Vec::new();
    for &target in targets {
        // A concurrent rebuild may leave the index under a new OID.
        let (namespace, name, _) = before.snapshot().class_identity(target)?;
        match snap.class_in_namespace(namespace, name)? {
            ClassRef::Relation(table) if snap.relation(table)?.partition_key.is_some() => {
                for member in snap.inheritance_tree(table) {
                    if snap.relation(member)?.partition_key.is_none() {
                        out.extend(of_table(member));
                    }
                }
            }
            ClassRef::Relation(table) => out.extend(of_table(table)),
            ClassRef::Index(index) => out.extend(crate::utility::rebuilt_for_index(snap, index).ok()?),
            _ => return None,
        }
    }
    Some(out)
}

fn extensibility(
    stmt: &ExtDdl,
    tag: &str,
    changes: &Changes,
    before: &CatalogEnv,
    after: &CatalogEnv,
) -> Result<Option<Vec<Command>>> {
    use ExtDdl as E;
    let list = |addr: Option<ObjectAddress>| {
        Some(addr.map(|addr| Command::Object { addr, tag: tag.to_string() }).into_iter().collect::<Vec<_>>())
    };
    // An object that kept its OID is found under the name the statement gave.
    let named = |object: &ExtObjRef| -> Result<Option<ObjectAddress>> {
        match resolve_ext_object(before, object, true)? {
            Some(addr) => Ok(Some(addr)),
            None => resolve_ext_object(after, object, true),
        }
    };
    let made = |class: ObjClass| list(changes.made(class));
    Ok(match stmt {
        E::CreateStatistics(_) => made(ObjClass::Statistic),
        E::AlterStatistics { name, .. } | E::SetStatisticsTarget { name, .. } => {
            list(named(&ExtObjRef::Statistic(name.clone()))?)
        }
        E::CreateTsConfig { .. } | E::AlterTsConfig { .. } | E::MapTsConfig { .. } => made(ObjClass::TsConfig),
        E::CreateTsDictionary { .. } | E::AlterTsDictionaryOptions { .. } | E::AlterTsDictionary { .. } => {
            made(ObjClass::TsDictionary)
        }
        E::CreateTsSupport { template, .. } | E::AlterTsSupport { template, .. } => {
            made(if *template { ObjClass::TsTemplate } else { ObjClass::TsParser })
        }
        E::CreateOperator { .. } => {
            // The commutator and negator it names may be created as shells.
            let snap = after.snapshot();
            let complete = |a: &&ObjectAddress| {
                a.class == ObjClass::Operator && snap.user_operator(a.oid).is_some_and(|o| o.proc != 0)
            };
            list(changes.created.iter().find(complete).or_else(|| changes.written.iter().find(complete)).copied())
        }
        E::AlterOperatorSet { op, .. } | E::AlterOperatorOwner { op, .. } | E::AlterOperatorSchema { op, .. } => {
            list(named(&ExtObjRef::Operator(op.clone()))?)
        }
        E::CreateAggregate { .. } => made(ObjClass::Proc),
        E::CreateOpFamily { .. } => made(ObjClass::OpFamily),
        E::CreatePublication { .. } => made(ObjClass::Publication),
        E::CreateSubscription { .. } => made(ObjClass::Subscription),
        E::AlterSubscription { name, .. } => list(named(&ExtObjRef::Subscription(name.clone()))?),
        E::AlterPublicationOptions { name, .. }
        | E::AlterPublication { name, .. }
        | E::AlterPublicationMembers { name, .. } => {
            list(named(&ExtObjRef::Publication(name.clone()))?)
        }
        E::CreateOpClass { .. } => {
            // The class brings a family of its own name if none was named or exists.
            let family = changes.created(ObjClass::OpFamily);
            let family = family.map(|addr| Command::Object { addr, tag: "CREATE OPERATOR FAMILY".to_string() });
            made(ObjClass::OpClass).map(|class| family.into_iter().chain(class).collect())
        }
        E::AlterOpFamilyAdd { name, method, .. }
        | E::AlterOpFamilyDrop { name, method, .. }
        | E::AlterOpFamily { name, method, .. } => {
            list(named(&ExtObjRef::OpFamily { name: name.clone(), method: method.clone() })?)
        }
        E::AlterOpClass { name, method, .. } => {
            list(named(&ExtObjRef::OpClass { name: name.clone(), method: method.clone() })?)
        }
        E::CreateCast { .. } => made(ObjClass::Cast),
        E::CreateConversion { .. } => made(ObjClass::Conversion),
        E::AlterConversion { name, .. } => list(named(&ExtObjRef::Conversion(name.clone()))?),
        E::CreateCollation { .. } => made(ObjClass::Collation),
        E::AlterCollation { name, .. } => list(named(&ExtObjRef::Collation(name.clone()))?),
        E::CreateExtension { name, .. } => {
            let addr = resolve_ext_object(after, &ExtObjRef::Extension(name.clone()), true)?;
            list(addr.filter(|a| changes.created.contains(a)))
        }
        // An update to the version it has does nothing; another one runs a script.
        E::AlterExtensionUpdate { .. } if changes.written.is_empty() => Some(Vec::new()),
        E::AlterExtensionUpdate { .. } => None,
        E::AlterExtensionSchema { name, .. } | E::AlterExtensionMember { name, .. } => {
            list(named(&ExtObjRef::Extension(name.clone()))?)
        }
        E::DependsOnExtension { object, .. } | E::Comment { object, .. } => list(named(object)?),
        E::CreateAccessMethod { .. } => made(ObjClass::AccessMethod),
        E::Foreign(foreign) => match foreign {
            ForeignDdl::CreateWrapper { .. }
            | ForeignDdl::AlterWrapper { .. }
            | ForeignDdl::Alter { kind: ForeignKind::Wrapper, .. } => made(ObjClass::ForeignDataWrapper),
            ForeignDdl::CreateServer { .. }
            | ForeignDdl::AlterServer { .. }
            | ForeignDdl::Alter { kind: ForeignKind::Server, .. } => made(ObjClass::ForeignServer),
            ForeignDdl::CreateMapping { .. } | ForeignDdl::AlterMapping { .. } => made(ObjClass::UserMapping),
            ForeignDdl::TableOptions { table, .. } => {
                let class = after.lookup_class(table.schema.as_deref(), &table.name)?;
                list(class.map(|c| ObjectAddress::relation(class_oid(c))))
            }
            // IMPORT FOREIGN SCHEMA creates nothing: its handler is the only way to get tables.
            ForeignDdl::DropMapping { .. } | ForeignDdl::Drop { .. } | ForeignDdl::ImportSchema { .. } => Some(Vec::new()),
        },
        E::CreateLanguage { .. } => made(ObjClass::Language),
        E::AlterLanguage { name, .. } => list(named(&ExtObjRef::Language(name.clone()))?),
        E::CreateTransform { .. } => made(ObjClass::Transform),
        E::CreateType { name, .. } => {
            // A range type comes with its multirange type.
            let snap = after.snapshot();
            let is_named = |a: &&ObjectAddress| {
                a.class == ObjClass::Type && snap.type_name(a.oid).is_some_and(|n| n == name.name)
            };
            list(changes.created.iter().chain(&changes.written).find(is_named).copied())
        }
        E::AlterTypeSet { ty, .. } => list(Some(ObjectAddress::type_(*ty))),
        E::DropStatistics { .. }
        | E::DropPublications { .. }
        | E::DropSubscription { .. }
        | E::DropTsConfig { .. }
        | E::DropTsDictionaries { .. }
        | E::DropTsParsers { .. }
        | E::DropOperators { .. }
        | E::DropOpFamilies { .. }
        | E::DropOpClasses { .. }
        | E::DropCast { .. }
        | E::DropConversions { .. }
        | E::DropCollations { .. }
        | E::DropExtensions { .. }
        | E::DropAccessMethod { .. }
        | E::DropLanguages { .. }
        | E::DropTransform { .. } => Some(Vec::new()),
        // Event triggers fire none themselves, and no label provider is ever loaded.
        E::CreateEventTrigger { .. } | E::AlterEventTrigger { .. } | E::DropEventTriggers { .. } | E::SecurityLabel { .. } => {
            None
        }
    })
}
