//! Apply the row and sequence changes a branch made since its fork point to the branch it was
//! forked from. The rules are in `contracts/amendments/pgarbor-branches-apply.md`.
//!
//! The fork point and the branch head are frozen as two temporary branches. All writes happen in one
//! transaction on the parent, which holds EXCLUSIVE locks on its tables, and are committed only if
//! the tables of the parent then hold exactly their previous rows plus the changes of the branch.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

use pgarbor_branches::{BranchRef, CompareOptions, CreateOptions, CreateSource, ForkStatus, SpaceKind};
use pgarbor_catalog::builtin::BOOTSTRAP_SUPERUSER;
use pgarbor_catalog::describe::describe;
use pgarbor_catalog::diff::{diff_schemas, SchemaChange};
use pgarbor_catalog::model::ExtObject;
use pgarbor_catalog::{CatalogData, CatalogEnv, CatalogSnapshot, ObjClass, ObjectAddress, SearchPath};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::Datum;

use crate::database::Database;
use crate::session::Session;
use crate::types::{SessionOptions, StatementResult};

/// Outcome of [`Database::apply_branch`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplyReport {
    pub branch: String,
    pub parent: String,
    /// Everything that keeps the branch from being applied. Nothing is written unless it is empty.
    pub conflicts: Vec<String>,
    /// The statements that carry the changes to the parent, in the order they are first tried;
    /// empty when a conflict is found before anything is written.
    pub changes: Vec<String>,
    pub inserted: u64,
    pub updated: u64,
    pub deleted: u64,
    pub sequences: u64,
    /// True when the changes were committed (false for a dry run or with conflicts).
    pub applied: bool,
}

/// A row as the text output of its columns.
type Row = Vec<Option<String>>;
/// Rows by identity (primary key values, or the whole row) with the rows sharing that identity.
type Rows = BTreeMap<Row, Vec<Row>>;

#[derive(Clone, Debug)]
struct Table {
    oid: String,
    /// `schema.name` as in the schema diff.
    name: String,
    /// Quoted and schema-qualified.
    sql: String,
}

#[derive(Debug)]
struct Shape {
    columns: Vec<String>,
    /// Positions of the primary key columns in `columns`; empty without a primary key.
    key: Vec<usize>,
    identity: bool,
}

#[derive(Debug)]
struct RowChange {
    key: Row,
    before: Option<Row>,
    after: Option<Row>,
}

struct TableChanges {
    table: Table,
    shape: Shape,
    changes: Vec<RowChange>,
}

/// `last_value` and `is_called` of a sequence.
type Position = (i64, bool);

struct SequenceChange {
    name: String,
    sql: String,
    increment: i64,
    /// Where the parent's sequence was when the change was worked out.
    seen: Position,
    target: Position,
}

/// Temporary branches, deleted on drop.
struct Frozen<'a> {
    db: &'a Database,
    names: Vec<String>,
}

impl Frozen<'_> {
    fn create(&mut self, source: CreateSource) -> Result<String> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let name = format!("pgarbor_apply_{nanos}_{}", COUNTER.fetch_add(1, Ordering::Relaxed));
        self.db.inner.engine.create_branch(&name, &source, &CreateOptions::default())?;
        self.names.push(name.clone());
        Ok(name)
    }
}

impl Drop for Frozen<'_> {
    fn drop(&mut self) {
        for name in &self.names {
            // A branch left behind holds pages but changes nothing; it can be deleted by hand.
            let _ = self.db.delete_branch(name, false);
        }
    }
}

impl Database {
    /// Apply what branch `name` changed since its fork point to the branch it was forked from.
    /// With `dry_run` the changes are checked against the parent and rolled back.
    pub fn apply_branch(&self, name: &str, dry_run: bool) -> Result<ApplyReport> {
        let branches = self.inner.engine.branches();
        let record = branches.get(&BranchRef::name(name))?;
        let source = match record.fork_status() {
            ForkStatus::Recorded(fork) if fork.source != record.id => fork.source,
            _ => {
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("branch \"{name}\" was not forked from another branch"),
                ))
            }
        };
        let parent = branches.get(&BranchRef::Id(source))?;
        if !parent.is_active() {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("parent of branch \"{name}\" has been deleted"),
            ));
        }
        if !record.extra_databases.is_empty() || !parent.extra_databases.is_empty() {
            return Err(PgError::unimplemented("BR-06", "applying branches with several databases"));
        }

        let mut frozen = Frozen { db: self, names: Vec::new() };
        let base = frozen.create(CreateSource::ForkPoint(BranchRef::name(name)))?;
        let head = frozen.create(CreateSource::branch(name))?;
        let mut report =
            ApplyReport { branch: name.to_string(), parent: parent.name.clone(), ..ApplyReport::default() };

        let base_catalog = crate::bootstrap::read_catalog(self, &base)?.1;
        let head_catalog = crate::bootstrap::read_catalog(self, &head)?.1;
        let ours = diff_schemas(&base_catalog, &head_catalog)?;
        let ours_other = other_changes(&base_catalog, &head_catalog)?;
        if ours.is_empty() && ours_other.is_empty() && !same_schema(base_catalog.data(), head_catalog.data()) {
            report.conflicts.push("the branch changed catalog entries that cannot be compared by name".to_string());
        }
        let mut base_session = open(self, &base)?;
        let mut head_session = open(self, &head)?;
        let tables = tables(&mut head_session, "'r'")?;
        let stored = self.stored_changes(&base, &head, &mut head_session, &tables, &mut report.conflicts)?;

        let mut changed = Vec::new();
        let mut sequences = Vec::new();
        for table in &tables {
            // A table the branch redefined is a conflict already, and its rows may not be comparable.
            if !stored.contains(&table.oid) || ours.iter().any(|c| on_table(c, &table.name)) {
                continue;
            }
            let shape = shape(&mut head_session, table)?;
            let before = read(&mut base_session, table, &shape)?;
            let after = read(&mut head_session, table, &shape)?;
            let changes = changes(&before, &after);
            if !changes.is_empty() {
                if shape.key.is_empty() {
                    report.conflicts.push(format!("table {} has no primary key to identify its rows", table.name));
                }
                changed.push(TableChanges { table: table.clone(), shape, changes });
            }
        }

        let mut target = open(self, &parent.name)?;
        // LOCK comes before anything that takes the transaction's snapshot.
        let locked = self::tables(&mut target, "'r'")?;
        target.simple_query("BEGIN ISOLATION LEVEL REPEATABLE READ")?;
        for table in &locked {
            target.simple_query(&format!("LOCK TABLE ONLY {} IN EXCLUSIVE MODE", table.sql))?;
        }
        let parent_catalog = crate::bootstrap::read_catalog(self, &parent.name)?.1;
        let theirs = diff_schemas(&base_catalog, &parent_catalog)?;
        schema_conflicts(&ours, &theirs, &changed, &mut report.conflicts);
        let theirs_other = other_changes(&base_catalog, &parent_catalog)?;
        for name in &ours_other {
            report.conflicts.push(format!("{name} {}", branch_change(theirs_other.contains(name))));
        }

        // Sequences have no transactional history: compare their three states.
        for seq in self::tables(&mut head_session, "'S'")? {
            // A sequence the branch created or altered is a conflict already.
            if ours.iter().any(|c| c.name == seq.name) {
                continue;
            }
            let after = sequence(&mut head_session, &seq.sql)?;
            let before = sequence(&mut base_session, &seq.sql)?;
            if before == after || theirs.iter().any(|c| c.name == seq.name) {
                if before != after {
                    report.conflicts.push(format!("sequence {} changed on both sides", seq.name));
                }
                continue;
            }
            let seen = sequence(&mut target, &seq.sql)?;
            let (increment, cycle) = sequence_options(&mut target, &seq)?;
            let mut position = after;
            if seen != before && seen != after {
                // Both sides handed out values: never go back over either.
                if cycle {
                    report.conflicts.push(format!("cycling sequence {} advanced on both sides", seq.name));
                    continue;
                }
                if further_along(increment, seen, after) {
                    position = seen;
                }
            }
            if position != seen {
                sequences.push(SequenceChange { name: seq.name, sql: seq.sql, increment, seen, target: position });
            }
        }

        // Rows changed on both sides since the fork.
        let mut expected: BTreeMap<String, (Table, Shape, Rows)> = BTreeMap::new();
        for table in &locked {
            let shape = shape(&mut target, table)?;
            let rows = match theirs.iter().any(|c| on_table(c, &table.name)) {
                // Its columns may differ; a change of the branch to it is already a conflict.
                true if changed.iter().any(|t| t.table.name == table.name) => continue,
                _ => read(&mut target, table, &shape)?,
            };
            expected.insert(table.name.clone(), (table.clone(), shape, rows));
        }
        for t in &changed {
            let Some((_, _, current)) = expected.get_mut(&t.table.name) else {
                if !theirs.iter().any(|c| on_table(c, &t.table.name)) {
                    report.conflicts.push(format!("table {} is not on the parent", t.table.name));
                }
                continue;
            };
            if t.shape.key.is_empty() {
                continue;
            }
            let before_fork = read(&mut base_session, &t.table, &t.shape)?;
            for change in &t.changes {
                if current.get(&change.key) != before_fork.get(&change.key) {
                    report.conflicts.push(format!(
                        "row ({}) of table {} changed on both sides",
                        describe_key(&t.shape, &change.key),
                        t.table.name
                    ));
                    continue;
                }
                match &change.after {
                    Some(row) => current.insert(change.key.clone(), vec![row.clone()]),
                    None => current.remove(&change.key),
                };
            }
            let hooks = scalar(
                &mut target,
                &format!(
                    "SELECT ((SELECT count(*) FROM pg_catalog.pg_trigger WHERE tgrelid = {0} AND NOT tgisinternal \
                     AND tgenabled <> 'D') + (SELECT count(*) FROM pg_catalog.pg_rewrite WHERE ev_class = {0}))::text",
                    lookup_oid(&locked, &t.table.name)?
                ),
            )?;
            if hooks != "0" {
                report.conflicts.push(format!(
                    "table {} has triggers or rules, which would run again for rows the branch already wrote",
                    t.table.name
                ));
            }
        }

        if !report.conflicts.is_empty() {
            target.simple_query("ROLLBACK")?;
            return Ok(report);
        }

        write(&mut target, &changed, &mut report)?;
        // Deferred constraints are checked now: a dry run has no COMMIT to report them, and a COMMIT
        // that failed on them would leave the sequences set, because setval cannot be rolled back.
        target.simple_query("SET CONSTRAINTS ALL IMMEDIATE")?;
        for (table, shape, rows) in expected.values() {
            if read(&mut target, table, shape)? != *rows {
                report.conflicts.push(format!(
                    "applying the changes would also change other rows of table {} (a referential action, for example)",
                    table.name
                ));
            }
        }
        report.sequences = sequences.len() as u64;
        report.changes.extend(sequences.iter().map(setval));
        if dry_run || !report.conflicts.is_empty() {
            target.simple_query("ROLLBACK")?;
            return Ok(report);
        }
        // setval is not transactional, so it runs last.
        for seq in &sequences {
            // nextval() does not wait for the table locks, so the parent may have moved on.
            let now = sequence(&mut target, &seq.sql)?;
            if now != seq.seen && further_along(seq.increment, now, seq.target) {
                continue;
            }
            target
                .simple_query(&setval(seq))
                .map_err(|e| e.with_detail(format!("While setting sequence {}.", seq.name)))?;
        }
        target.simple_query("COMMIT")?;
        report.applied = true;
        Ok(report)
    }

    /// OIDs of the tables of `head` whose stored rows differ from `base`. Differences that are not
    /// table rows, indexes, sequences or branch metadata are added to `conflicts`.
    fn stored_changes(
        &self,
        base: &str,
        head: &str,
        session: &mut Session,
        tables: &[Table],
        conflicts: &mut Vec<String>,
    ) -> Result<BTreeSet<String>> {
        let options = CompareOptions { max_differences: u64::MAX, samples_per_space: 0, include_pages: false };
        let report =
            self.inner.engine.branches().compare(&BranchRef::name(base), &BranchRef::name(head), &options)?;
        let indexes: BTreeSet<String> = self::tables(session, "'i', 'I'")?.into_iter().map(|t| t.oid).collect();
        let mut changed = BTreeSet::new();
        for space in report.spaces {
            match space.space {
                // The catalogs are compared object by object.
                SpaceKind::Catalog | SpaceKind::Sequences | SpaceKind::BranchMeta => {}
                SpaceKind::Relation(oid) if tables.iter().any(|t| t.oid == oid.to_string()) => {
                    changed.insert(oid.to_string());
                }
                SpaceKind::Relation(oid) if indexes.contains(&oid.to_string()) => {}
                other => conflicts.push(format!("the branch changed data that cannot be applied ({other:?})")),
            }
        }
        Ok(changed)
    }
}

fn open(db: &Database, branch: &str) -> Result<Session> {
    let guc = |name: &str, value: &str| (name.to_string(), value.to_string());
    let startup_gucs = vec![
        guc("search_path", ""),
        guc("datestyle", "ISO, YMD"),
        guc("intervalstyle", "postgres"),
        guc("timezone", "UTC"),
        guc("extra_float_digits", "1"),
        guc("bytea_output", "hex"),
    ];
    crate::bootstrap::connect_internal(db, branch, SessionOptions { startup_gucs, ..SessionOptions::default() })
}

fn query(session: &mut Session, sql: &str) -> Result<Vec<Row>> {
    let Some(StatementResult::Rows { rows, .. }) = session.simple_query(sql)?.pop().map(|o| o.result) else {
        return Err(PgError::internal("query returned no rows result"));
    };
    rows.into_iter()
        .map(|row| {
            row.into_iter()
                .map(|value| match value {
                    Datum::Null => Ok(None),
                    Datum::Text(text) => Ok(Some(text)),
                    _ => Err(PgError::internal("expected a text column")),
                })
                .collect()
        })
        .collect()
}

fn scalar(session: &mut Session, sql: &str) -> Result<String> {
    query(session, sql)?
        .pop()
        .and_then(|mut row| row.pop())
        .flatten()
        .ok_or_else(|| PgError::internal("query returned no value"))
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn literal(value: &Option<String>) -> String {
    match value {
        None => "NULL".to_string(),
        Some(v) if v.contains('\\') => format!("E'{}'", v.replace('\\', "\\\\").replace('\'', "''")),
        Some(v) => format!("'{}'", v.replace('\'', "''")),
    }
}

/// User relations of the given `relkind`s, without temporary ones.
fn tables(session: &mut Session, kinds: &str) -> Result<Vec<Table>> {
    let rows = query(
        session,
        &format!(
            "SELECT c.oid::text, n.nspname::text, c.relname::text FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ({kinds}) AND c.relpersistence <> 't' \
             AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast') ORDER BY 2, 3"
        ),
    )?;
    rows.into_iter()
        .map(|row| match <[Option<String>; 3]>::try_from(row) {
            Ok([Some(oid), Some(schema), Some(name)]) => Ok(Table {
                oid,
                sql: format!("{}.{}", quote(&schema), quote(&name)),
                name: format!("{schema}.{name}"),
            }),
            _ => Err(PgError::internal("incomplete pg_class row")),
        })
        .collect()
}

fn lookup_oid<'a>(tables: &'a [Table], name: &str) -> Result<&'a str> {
    tables.iter().find(|t| t.name == name).map(|t| t.oid.as_str()).ok_or_else(|| PgError::internal("table not listed"))
}

/// Stored columns (generated ones follow from the others) and the primary key of `table`.
fn shape(session: &mut Session, table: &Table) -> Result<Shape> {
    let oid = scalar(session, &format!("SELECT {}::pg_catalog.regclass::oid::text", literal(&Some(table.sql.clone()))))?;
    let attributes = query(
        session,
        &format!(
            "SELECT attname::text, attnum::text, attidentity::text FROM pg_catalog.pg_attribute \
             WHERE attrelid = {oid} AND attnum > 0 AND NOT attisdropped AND attgenerated = '' ORDER BY attnum"
        ),
    )?;
    let primary = query(
        session,
        &format!(
            "SELECT indnkeyatts::text, indkey::text FROM pg_catalog.pg_index WHERE indrelid = {oid} AND indisprimary"
        ),
    )?;
    let key_numbers: Vec<String> = match primary.first().map(Vec::as_slice) {
        Some([Some(count), Some(numbers)]) => {
            let count = count.parse().map_err(|_| PgError::internal("indnkeyatts is not a number"))?;
            numbers.split_whitespace().take(count).map(str::to_string).collect()
        }
        _ => Vec::new(),
    };
    let mut shape = Shape { columns: Vec::new(), key: Vec::new(), identity: false };
    for row in attributes {
        let [Some(name), Some(number), identity] = row.as_slice() else {
            return Err(PgError::internal("incomplete pg_attribute row"));
        };
        if key_numbers.contains(number) {
            shape.key.push(shape.columns.len());
        }
        shape.identity |= identity.as_deref() == Some("a");
        shape.columns.push(quote(name));
    }
    Ok(shape)
}

fn read(session: &mut Session, table: &Table, shape: &Shape) -> Result<Rows> {
    // format() uses the type's output function; num_nulls sees only a null value itself.
    let columns: Vec<String> = shape
        .columns
        .iter()
        .map(|c| format!("CASE WHEN pg_catalog.num_nulls({c}) = 0 THEN pg_catalog.format('%s', {c}) END"))
        .collect();
    let mut rows = Rows::new();
    for row in query(session, &format!("SELECT {} FROM ONLY {}", columns.join(", "), table.sql))? {
        let key = match shape.key.is_empty() {
            true => row.clone(),
            false => shape.key.iter().filter_map(|&i| row.get(i).cloned()).collect(),
        };
        rows.entry(key).or_default().push(row);
    }
    rows.values_mut().for_each(|same| same.sort());
    Ok(rows)
}

fn changes(before: &Rows, after: &Rows) -> Vec<RowChange> {
    let keys: BTreeSet<&Row> = before.keys().chain(after.keys()).collect();
    keys.into_iter()
        .filter(|key| before.get(*key) != after.get(*key))
        .map(|key| RowChange {
            key: key.clone(),
            before: before.get(key).and_then(|rows| rows.first().cloned()),
            after: after.get(key).and_then(|rows| rows.first().cloned()),
        })
        .collect()
}

fn describe_key(shape: &Shape, key: &Row) -> String {
    let names: Vec<&str> = shape.key.iter().filter_map(|&i| shape.columns.get(i).map(String::as_str)).collect();
    let values: Vec<String> = key.iter().map(literal).collect();
    format!("{}) = ({}", names.join(", "), values.join(", "))
}

/// Whether a schema change concerns the table `name` or something that belongs to it.
fn on_table(change: &SchemaChange, name: &str) -> bool {
    change.name.strip_prefix(name).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

fn branch_change(both_sides: bool) -> &'static str {
    match both_sides {
        true => "changed on both sides",
        false => "changed on the branch (schema changes are not applied)",
    }
}

/// Keys whose values differ, or that only one of the maps has.
fn differing<V: PartialEq>(a: &BTreeMap<Oid, V>, b: &BTreeMap<Oid, V>) -> BTreeSet<Oid> {
    a.keys().chain(b.keys()).copied().filter(|oid| a.get(oid) != b.get(oid)).collect()
}

/// Names of the objects that differ between `base` and `side` and that the schema diff does not
/// describe: triggers, policies, rules, role memberships, and operators, extensions and the like.
fn other_changes(base: &CatalogSnapshot, side: &CatalogSnapshot) -> Result<BTreeSet<String>> {
    let (a, b) = (base.data(), side.data());
    let mut changed: Vec<ObjectAddress> =
        differing(&a.triggers, &b.triggers).into_iter().map(|oid| ObjectAddress::new(ObjClass::Trigger, oid)).collect();
    let mut unaddressed = BTreeSet::new();
    for oid in differing(&a.ext, &b.ext) {
        let Some(object) = b.ext.get(&oid).or_else(|| a.ext.get(&oid)) else { continue };
        // These have no object address of their own, so they are named here.
        match object {
            ExtObject::DefaultAcl(_) => unaddressed.insert(format!("default privileges with OID {oid}")),
            ExtObject::RoleSetting(_) => unaddressed.insert(format!("role setting with OID {oid}")),
            ExtObject::DroppedBuiltin(_) => unaddressed.insert(format!("dropped built-in object with OID {oid}")),
            _ => {
                changed.extend(ext_address(object));
                false
            }
        };
    }
    for (oid, old) in &a.relations {
        let Some(new) = b.relations.get(oid).filter(|new| *new != old) else { continue };
        let policies = |list: &[pgarbor_catalog::model::Policy]| list.iter().map(|p| (p.oid, p.clone())).collect();
        let rules = |list: &[pgarbor_catalog::model::Rule]| list.iter().map(|r| (r.oid, r.clone())).collect();
        let policies = differing(&policies(&old.policies), &policies(&new.policies));
        let rules = differing(&rules(&old.rules), &rules(&new.rules));
        changed.extend(policies.into_iter().map(|oid| ObjectAddress::new(ObjClass::Policy, oid)));
        changed.extend(rules.into_iter().map(|oid| ObjectAddress::new(ObjClass::Rewrite, oid)));
    }

    let path = SearchPath::parse("\"\"")?;
    let old_env = CatalogEnv::new(base.clone(), &path, BOOTSTRAP_SUPERUSER)?;
    let new_env = CatalogEnv::new(side.clone(), &path, BOOTSTRAP_SUPERUSER)?;
    let mut names = unaddressed;
    for address in changed {
        let name = match describe(&new_env, &address)? {
            Some(name) => Some(name),
            None => describe(&old_env, &address)?,
        };
        names.insert(name.unwrap_or_else(|| format!("{:?} with OID {}", address.class, address.oid)));
    }
    let role = |oid: Oid| side.role(oid).or_else(|| base.role(oid)).map_or_else(|| oid.to_string(), |r| r.name.clone());
    for oid in differing(&a.memberships, &b.memberships) {
        if let Some(m) = b.memberships.get(&oid).or_else(|| a.memberships.get(&oid)) {
            names.insert(format!("membership of role {} in role {}", role(m.member), role(m.role)));
        }
    }
    for oid in differing(&a.parameter_acls, &b.parameter_acls) {
        if let Some(p) = b.parameter_acls.get(&oid).or_else(|| a.parameter_acls.get(&oid)) {
            names.insert(format!("privileges for parameter {}", p.name));
        }
    }
    Ok(names)
}

fn ext_address(object: &ExtObject) -> Option<ObjectAddress> {
    let class = match object {
        ExtObject::Operator(_) => ObjClass::Operator,
        // Keyed by the OID of its function.
        ExtObject::Aggregate(_) => ObjClass::Proc,
        // Keyed by the OID of the built-in routine whose ACL it replaces.
        ExtObject::BuiltinRoutineAcl(_) => ObjClass::Proc,
        ExtObject::TypeAcl(_) => ObjClass::Type,
        ExtObject::OpFamily(_) => ObjClass::OpFamily,
        ExtObject::OpClass(_) => ObjClass::OpClass,
        ExtObject::Cast(_) => ObjClass::Cast,
        ExtObject::Conversion(_) => ObjClass::Conversion,
        ExtObject::Collation(_) => ObjClass::Collation,
        ExtObject::Extension(_) => ObjClass::Extension,
        ExtObject::TsConfig(_) => ObjClass::TsConfig,
        ExtObject::Statistic(_) => ObjClass::Statistic,
        ExtObject::TsDict(_) => ObjClass::TsDictionary,
        ExtObject::Language(_) => ObjClass::Language,
        ExtObject::Transform(_) => ObjClass::Transform,
        ExtObject::EventTrigger(_) => ObjClass::EventTrigger,
        ExtObject::AccessMethod(_) => ObjClass::AccessMethod,
        ExtObject::ForeignDataWrapper(_) => ObjClass::ForeignDataWrapper,
        ExtObject::ForeignServer(_) => ObjClass::ForeignServer,
        ExtObject::UserMapping(_) => ObjClass::UserMapping,
        ExtObject::DefaultAcl(_) | ExtObject::RoleSetting(_) | ExtObject::DroppedBuiltin(_) => return None,
    };
    Some(ObjectAddress::new(class, object.oid()))
}

/// Whether two catalogs define the same objects. What ANALYZE collected is not part of a definition.
fn same_schema(a: &CatalogData, b: &CatalogData) -> bool {
    let definitions = |data: &CatalogData| CatalogData { stats: BTreeMap::new(), ..data.clone() };
    definitions(a) == definitions(b)
}

fn schema_conflicts(
    ours: &[SchemaChange],
    theirs: &[SchemaChange],
    changed: &[TableChanges],
    conflicts: &mut Vec<String>,
) {
    for change in ours {
        let both = theirs.iter().any(|c| c.object_type == change.object_type && c.name == change.name);
        conflicts.push(format!("{} {} {}", change.object_type, change.name, branch_change(both)));
    }
    for t in changed {
        for change in theirs.iter().filter(|c| on_table(c, &t.table.name)) {
            conflicts.push(format!(
                "{} {} changed on the parent while the branch changed rows of table {}",
                change.object_type, change.name, t.table.name
            ));
        }
    }
}

fn sequence(session: &mut Session, seq: &str) -> Result<Position> {
    let row = query(session, &format!("SELECT last_value::text, is_called::text FROM {seq}"))?;
    match row.first().map(Vec::as_slice) {
        Some([Some(value), Some(called)]) => Ok((
            value.parse().map_err(|_| PgError::internal("last_value is not a number"))?,
            called.starts_with('t'),
        )),
        _ => Err(PgError::internal("sequence returned no state")),
    }
}

/// Whether a sequence at `a` has handed out more values than one at `b`.
fn further_along(increment: i64, a: Position, b: Position) -> bool {
    let by_value = if increment > 0 { a.0.cmp(&b.0) } else { b.0.cmp(&a.0) };
    by_value.then(a.1.cmp(&b.1)).is_gt()
}

/// Increment and CYCLE of a sequence.
fn sequence_options(session: &mut Session, seq: &Table) -> Result<(i64, bool)> {
    let row = query(
        session,
        &format!(
            "SELECT seqincrement::text, seqcycle::text FROM pg_catalog.pg_sequence \
             WHERE seqrelid = {}::pg_catalog.regclass",
            literal(&Some(seq.sql.clone()))
        ),
    )?;
    match row.first().map(Vec::as_slice) {
        Some([Some(increment), Some(cycle)]) => Ok((
            increment.parse().map_err(|_| PgError::internal("seqincrement is not a number"))?,
            cycle.starts_with('t'),
        )),
        _ => Err(PgError::internal("sequence has no options")),
    }
}

/// One INSERT, UPDATE or DELETE that carries a row change to the parent.
fn statement(t: &TableChanges, change: &RowChange) -> String {
    let columns = &t.shape.columns;
    let matching = || {
        let terms: Vec<String> = t
            .shape
            .key
            .iter()
            .zip(&change.key)
            .filter_map(|(&i, v)| columns.get(i).map(|c| format!("{c} = {}", literal(v))))
            .collect();
        terms.join(" AND ")
    };
    match (&change.before, &change.after) {
        (_, None) => format!("DELETE FROM ONLY {} WHERE {}", t.table.sql, matching()),
        (None, Some(row)) => {
            let values: Vec<String> = row.iter().map(literal).collect();
            let overriding = if t.shape.identity { " OVERRIDING SYSTEM VALUE" } else { "" };
            match columns.is_empty() {
                true => format!("INSERT INTO {} DEFAULT VALUES", t.table.sql),
                false => format!(
                    "INSERT INTO {} ({}){overriding} VALUES ({})",
                    t.table.sql,
                    columns.join(", "),
                    values.join(", ")
                ),
            }
        }
        (Some(before), Some(after)) => {
            let set: Vec<String> = columns
                .iter()
                .zip(before.iter().zip(after))
                .filter(|(_, (old, new))| old != new)
                .map(|(c, (_, new))| format!("{c} = {}", literal(new)))
                .collect();
            format!("UPDATE ONLY {} SET {} WHERE {}", t.table.sql, set.join(", "), matching())
        }
    }
}

fn setval(seq: &SequenceChange) -> String {
    format!("SELECT pg_catalog.setval({}, {}, {})", literal(&Some(seq.sql.clone())), seq.target.0, seq.target.1)
}

/// Run all row changes, deletes last: ON DELETE CASCADE must not reach a row the branch moved to
/// another parent row before it deleted the old one. A statement that violates a constraint is retried after the
/// others, so that rows referring to each other can go in any order; the error is reported when a
/// whole pass makes no progress.
fn write(target: &mut Session, changed: &[TableChanges], report: &mut ApplyReport) -> Result<()> {
    let mut pending = Vec::new();
    let order: [fn(&RowChange) -> bool; 3] =
        [|c| c.before.is_none(), |c| c.before.is_some() && c.after.is_some(), |c| c.after.is_none()];
    for (pass, wanted) in order.iter().enumerate() {
        for t in changed {
            for change in t.changes.iter().filter(|c| wanted(c)) {
                report.changes.push(statement(t, change));
                pending.push((t, change.key.clone(), change.before.clone(), change.after.clone()));
                match pass {
                    0 => report.inserted += 1,
                    1 => report.updated += 1,
                    _ => report.deleted += 1,
                }
            }
        }
    }
    let mut first_error = None;
    while !pending.is_empty() {
        let before = pending.len();
        let mut failed = Vec::new();
        for (t, key, old, new) in pending {
            let change = RowChange { key, before: old, after: new };
            if let Some(error) = attempt(target, &statement(t, &change))? {
                first_error.get_or_insert(error);
                failed.push((t, change.key, change.before, change.after));
            }
        }
        if failed.len() == before {
            // Updates that exchange unique values block each other. Take the old rows out and put
            // the new ones in as inserts; a referential action this sets off is found by the
            // comparison of the parent's rows afterwards.
            let mut replaced = false;
            for (t, key, old, new) in &mut failed {
                if old.is_none() || new.is_none() {
                    continue;
                }
                let removal = RowChange { key: key.clone(), before: old.take(), after: None };
                if let Some(error) = attempt(target, &statement(t, &removal))? {
                    return Err(first_error.unwrap_or(error));
                }
                replaced = true;
            }
            if !replaced {
                return Err(first_error.unwrap_or_else(|| PgError::internal("no row change could be applied")));
            }
        }
        pending = failed;
    }
    Ok(())
}

/// Run one row change; a constraint violation is undone and returned.
fn attempt(target: &mut Session, sql: &str) -> Result<Option<PgError>> {
    target.simple_query("SAVEPOINT pgarbor_apply")?;
    let violation = match target.simple_query(sql) {
        Ok(_) => None,
        // Class 23: integrity constraint violation.
        Err(e) if e.sqlstate.0.starts_with(b"23") => {
            target.simple_query("ROLLBACK TO SAVEPOINT pgarbor_apply")?;
            Some(e)
        }
        Err(e) => return Err(e),
    };
    target.simple_query("RELEASE SAVEPOINT pgarbor_apply")?;
    Ok(violation)
}

#[cfg(test)]
mod tests {
    use crate::database::Database;
    use crate::types::OpenOptions;

    #[test]
    fn applies_disjoint_changes_and_refuses_rows_changed_on_both_sides() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).expect("create");
        let run = |branch: &str, sql: &str| {
            db.connect(Some(branch), Default::default()).expect("connect").simple_query(sql).expect("run");
        };
        run("main", "CREATE TABLE t (id serial PRIMARY KEY, v text); INSERT INTO t (v) VALUES ('a'), ('b')");
        db.create_branch("feat", "main").expect("branch");
        run("feat", "UPDATE t SET v = 'A' WHERE id = 1; INSERT INTO t (v) VALUES ('c')");
        run("main", "UPDATE t SET v = 'B' WHERE id = 2");
        let report = db.apply_branch("feat", false).expect("apply");
        assert!(report.applied, "{:?}", report.conflicts);
        assert_eq!((report.inserted, report.updated, report.deleted), (1, 1, 0));
        let again = db.apply_branch("feat", false).expect("apply again");
        assert!(!again.applied);
        assert!(!again.conflicts.is_empty());
    }

    #[test]
    fn applies_rows_that_exchanged_a_unique_value() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::create(dir.path().join("swap.pga"), OpenOptions::default()).expect("create");
        let run = |branch: &str, sql: &str| {
            db.connect(Some(branch), Default::default()).expect("connect").simple_query(sql).expect("run");
        };
        run("main", "CREATE TABLE t (id int PRIMARY KEY, u text UNIQUE); INSERT INTO t VALUES (1, 'a'), (2, 'b')");
        db.create_branch("feat", "main").expect("branch");
        run("feat", "UPDATE t SET u = 'x' WHERE id = 1");
        run("feat", "UPDATE t SET u = 'a' WHERE id = 2");
        run("feat", "UPDATE t SET u = 'b' WHERE id = 1");
        let report = db.apply_branch("feat", false).expect("apply");
        assert!(report.applied, "{:?}", report.conflicts);
        assert_eq!((report.inserted, report.updated, report.deleted), (0, 2, 0));
    }

    #[test]
    fn dry_run_lists_changes_and_checks_deferred_constraints() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::create(dir.path().join("apply.pga"), OpenOptions::default()).expect("create");
        let run = |branch: &str, sql: &str| {
            db.connect(Some(branch), Default::default()).expect("connect").simple_query(sql).expect("run");
        };
        run(
            "main",
            "CREATE TABLE p (id int PRIMARY KEY); INSERT INTO p VALUES (1); \
             CREATE TABLE c (id int PRIMARY KEY, p int REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
        );
        db.create_branch("feat", "main").expect("branch");
        run("feat", "INSERT INTO c VALUES (1, 1)");
        let report = db.apply_branch("feat", true).expect("dry run");
        assert!(!report.applied);
        assert_eq!(report.changes.len(), 1, "{:?}", report.changes);
        assert!(report.changes[0].starts_with("INSERT INTO "), "{:?}", report.changes);
        run("main", "DELETE FROM p");
        let error = db.apply_branch("feat", true).expect_err("foreign key");
        assert_eq!(error.sqlstate.0, *b"23503");
    }
}
