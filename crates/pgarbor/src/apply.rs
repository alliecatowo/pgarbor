//! Apply the row and sequence changes a branch made since its fork point to the branch it was
//! forked from. The rules are in `contracts/amendments/pgarbor-branches-apply.md`.
//!
//! The fork point and the branch head are frozen as two temporary branches. All writes happen in one
//! transaction on the parent, which holds EXCLUSIVE locks on its tables, and are committed only if
//! the tables of the parent then hold exactly their previous rows plus the changes of the branch.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};

use pgarbor_branches::{
    BranchRecord, BranchRef, CompareOptions, CreateOptions, CreateSource, DeleteOptions, ForkStatus,
    SpaceKind, POSTGRES_DATABASE_OID,
};
use pgarbor_catalog::builtin::BOOTSTRAP_SUPERUSER;
use pgarbor_catalog::describe::describe;
use pgarbor_catalog::diff::{diff_schemas, ChangeKind, SchemaChange};
use pgarbor_catalog::model::{ExtObject, ObjClass, Persistence, RelKind, TypeDef};
use pgarbor_catalog::snapshot::UserTypeRef;
use pgarbor_catalog::{CatalogData, CatalogEnv, CatalogSnapshot, ObjectAddress, SearchPath};
use pgarbor_core::sequence::{SequenceMerge, SequenceParams};
use pgarbor_common::{stack, BranchId, Oid, PgError, Result, SqlState};
use pgarbor_types::{Datum, IoCtx, TypeId};
use pgarbor_types::keycodec::{self, KeyColumn};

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
/// Pair primary keys by the same typed encoding the unique index uses. Tables without a key
/// still compare whole rows, as their changes cannot be replayed safely.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum RowIdentity {
    Primary(Vec<u8>),
    WholeRow(Row),
}
type Rows = BTreeMap<RowIdentity, Vec<Row>>;

#[derive(Clone, Debug)]
struct Table {
    oid: u32,
    /// `schema.name` as in the schema diff.
    name: String,
    /// Quoted and schema-qualified.
    sql: String,
}

#[derive(Clone, Debug)]
struct Shape {
    columns: Vec<String>,
    /// Whether a column can be written directly (generated columns are read but not assigned).
    writable: Vec<bool>,
    /// Positions of the primary key columns in `columns`; empty without a primary key.
    key: Vec<usize>,
    /// Positions of the columns of each other unique index over plain columns and all rows.
    unique: Vec<Vec<usize>>,
    /// Whether a column is `GENERATED ALWAYS AS IDENTITY`: an INSERT can supply its value with
    /// OVERRIDING SYSTEM VALUE, but no UPDATE can assign it.
    identity_always: Vec<bool>,
    /// Foreign keys from this table to itself: referencing and referenced positions in `columns`.
    self_references: Vec<(Vec<usize>, Vec<usize>)>,
}

#[derive(Clone, Debug)]
struct RowChange {
    key: RowIdentity,
    key_values: Row,
    before: Option<Row>,
    after: Option<Row>,
}

#[derive(Clone)]
struct TableChanges {
    table: Table,
    shape: Shape,
    changes: Vec<RowChange>,
}

/// Temporary branches, deleted on drop.
struct Frozen<'a> {
    db: &'a Database,
    ids: Vec<BranchId>,
}

impl Frozen<'_> {
    /// The fork point and the head of the branch `record` describes. Both are taken by id, so a
    /// branch that took over its name is never read, and a reset since `record` was read (which may
    /// have moved the fork point to another parent) is a serialization failure.
    fn fork_and_head(&mut self, record: &BranchRecord) -> Result<(BranchRef, BranchRef)> {
        let branch = BranchRef::Id(record.id);
        let base = self.create(CreateSource::ForkPoint(branch.clone()))?;
        let head = self.create(CreateSource::Branch(branch.clone()))?;
        if self.db.inner.engine.branches().get(&branch)?.fork_status() != record.fork_status() {
            return Err(PgError::new(SqlState::SERIALIZATION_FAILURE, "branch was reset during branch apply"));
        }
        Ok((base, head))
    }

    /// A new temporary branch. It is known by its id from here on, so renaming it or reusing its
    /// name redirects nothing.
    fn create(&mut self, source: CreateSource) -> Result<BranchRef> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let name = format!("pgarbor_apply_{nanos}_{}", COUNTER.fetch_add(1, Ordering::Relaxed));
        let record = self.db.inner.engine.create_branch(&name, &source, &CreateOptions::default())?;
        self.ids.push(record.id);
        Ok(BranchRef::Id(record.id))
    }
}

impl Drop for Frozen<'_> {
    fn drop(&mut self) {
        for id in &self.ids {
            // A branch left behind holds pages but changes nothing; it can be deleted by hand.
            let _ = self.db.inner.engine.delete_branch(&BranchRef::Id(*id), &DeleteOptions::default(), &Default::default());
        }
    }
}

impl Database {
    /// Apply what branch `name` changed since its fork point to the branch it was forked from.
    /// With `dry_run` the changes are checked against the parent and rolled back.
    pub fn apply_branch(&self, name: &str, dry_run: bool) -> Result<ApplyReport> {
        stack::deep(|| self.apply_branch_deep(name, dry_run))
    }

    fn apply_branch_deep(&self, name: &str, dry_run: bool) -> Result<ApplyReport> {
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

        let mut frozen = Frozen { db: self, ids: Vec::new() };
        let (base, head) = frozen.fork_and_head(&record)?;
        // From here on the parent is the one with the recorded id, whatever it or others are named.
        let parent_ref = BranchRef::Id(parent.id);
        let mut report =
            ApplyReport { branch: name.to_string(), parent: parent.name.clone(), ..ApplyReport::default() };

        let base_catalog = crate::bootstrap::read_catalog_of(self, &base, POSTGRES_DATABASE_OID)?.1;
        let head_catalog = crate::bootstrap::read_catalog_of(self, &head, POSTGRES_DATABASE_OID)?.1;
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
        let mut sequence_changes = Vec::new();
        for table in &tables {
            // A table the branch redefined is a conflict already, and its rows may not be comparable.
            if !stored.contains(&table.oid) || ours.iter().any(|c| on_table(c, table.oid, &base_catalog, &head_catalog)) {
                continue;
            }
            let shape = shape(&mut head_session, table)?;
            let before = read(&mut base_session, table, &shape)?;
            let after = read(&mut head_session, table, &shape)?;
            let changes = changes(&before, &after, &shape);
            if !changes.is_empty() {
                if shape.key.is_empty() {
                    report.conflicts.push(format!("table {} has no primary key to identify its rows", table.name));
                }
                changed.push(TableChanges { table: table.clone(), shape, changes });
            }
        }

        let mut target = open(self, &parent_ref)?;
        // The rows it replays hold `aclitem` values written with role OIDs (`read`).
        target.reads_role_oids = true;
        target.env = None;
        // LOCK comes before anything that takes the transaction's snapshot.
        let locked = self::tables(&mut target, "'r'")?;
        target.simple_query("BEGIN ISOLATION LEVEL REPEATABLE READ")?;
        for table in &locked {
            target.simple_query(&format!("LOCK TABLE ONLY {} IN EXCLUSIVE MODE", table.sql))?;
        }
        // Keep schema changes out while validating row shapes and sequence definitions.
        let txn = target.txn.as_mut().ok_or_else(|| PgError::internal("branch apply has no transaction"))?;
        let ddl_key = pgarbor_catalog::ddl_lock_key();
        let locked_ddl = txn.lock_key(&ddl_key, pgarbor_core::locks::LockMode::ForUpdate, pgarbor_core::WaitPolicy::Block)?;
        if !matches!(locked_ddl, pgarbor_core::LockOutcome::Unchanged) {
            return Err(PgError::new(SqlState::SERIALIZATION_FAILURE, "parent schema changed during branch apply"));
        }
        let parent_catalog = crate::bootstrap::read_catalog_of(self, &parent_ref, POSTGRES_DATABASE_OID)?.1;
        // Table discovery preceded locking. Under the DDL lock revalidate the set before replay;
        // a newly created referencing table must never be omitted from the final comparison.
        let listed: BTreeSet<_> = locked.iter().map(|t| t.oid).collect();
        let current: BTreeSet<_> = parent_catalog.user_relations()
            .filter(|r| r.kind == RelKind::Table && r.persistence != Persistence::Temp)
            .map(|r| r.oid).collect();
        if listed != current {
            return Err(PgError::new(SqlState::SERIALIZATION_FAILURE, "parent relation set changed during branch apply"));
        }
        let theirs = diff_schemas(&base_catalog, &with_fork_role_names(&base_catalog, &parent_catalog)?)?;
        schema_conflicts(&ours, &theirs, &changed, &base_catalog, &parent_catalog, &mut report.conflicts);
        let theirs_other = other_changes(&base_catalog, &parent_catalog)?;
        for name in &ours_other {
            report.conflicts.push(format!("{name} {}", branch_change(theirs_other.contains(name))));
        }

        // Sequences have no transactional history: compare their three states.
        for seq in self::tables(&mut head_session, "'S'")? {
            let altered = |c: &SchemaChange| c.address.class == ObjClass::Relation && c.address.oid == seq.oid;
            // A sequence the branch created or altered is a conflict already.
            if ours.iter().any(altered) {
                continue;
            }
            let after = sequence(&mut head_session, &seq)?;
            let before = sequence(&mut base_session, &seq)?;
            if before == after {
                continue;
            }
            if theirs.iter().any(altered) {
                report.conflicts.push(format!("sequence {} changed on both sides", seq.name));
                continue;
            }
            let current = sequence(&mut target, &seq)?;
            let params = parent_catalog.sequence(seq.oid).ok_or_else(|| PgError::internal("sequence not listed"))?;
            let merge = SequenceMerge {
                relid: seq.oid,
                params: SequenceParams {
                    name: seq.name.clone(), increment: params.increment, min_value: params.min,
                    max_value: params.max, start: params.start, cache: params.cache, cycle: params.cycle,
                },
                before,
                after,
            };
            match merge.resolve(current) {
                Ok(next) => {
                    sequence_changes.extend(next.map(|state| {
                        let name = literal(&Some(seq.sql.clone()));
                        format!("SELECT pg_catalog.setval({name}, {}, {})", state.last_value, state.is_called)
                    }));
                    // Recompute even when the parent's state currently needs no change.
                    sequences.push(merge);
                }
                Err(e) if e.sqlstate == SqlState::SERIALIZATION_FAILURE => report.conflicts.push(e.message),
                Err(e) => return Err(e),
            }
        }

        // Rows changed on both sides since the fork.
        let mut expected: BTreeMap<u32, (Table, Shape, Rows)> = BTreeMap::new();
        for table in &locked {
            let shape = shape(&mut target, table)?;
            let rows = match theirs.iter().any(|c| on_table(c, table.oid, &base_catalog, &parent_catalog)) {
                // Its columns may differ; a change of the branch to it is already a conflict.
                true if changed.iter().any(|t| t.table.oid == table.oid) => continue,
                _ => read(&mut target, table, &shape)?,
            };
            expected.insert(table.oid, (table.clone(), shape, rows));
        }
        for t in &changed {
            let Some((_, _, current)) = expected.get_mut(&t.table.oid) else {
                if !theirs.iter().any(|c| on_table(c, t.table.oid, &base_catalog, &parent_catalog)) {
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
                        describe_key(&t.shape, &change.key_values),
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
                    t.table.oid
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

        // The branch already made its sequence calls, which are merged below. Replaying its rows can
        // evaluate defaults again (ON DELETE SET DEFAULT, for one), which must not move the parent's.
        target.txn.as_mut().ok_or_else(|| PgError::internal("branch apply has no transaction"))?.detach_sequences();
        replay(&mut target, &changed, &expected, &mut report)?;
        report.sequences = sequence_changes.len() as u64;
        report.changes.append(&mut sequence_changes);
        if dry_run || !report.conflicts.is_empty() {
            target.simple_query("ROLLBACK")?;
            return Ok(report);
        }
        report.sequences = target.commit_branch_apply(&sequences)?;
        report.applied = true;
        Ok(report)
    }

    /// OIDs of the tables of `head` whose stored rows differ from `base`. Differences that are not
    /// table rows, indexes, sequences or branch metadata are added to `conflicts`.
    fn stored_changes(
        &self,
        base: &BranchRef,
        head: &BranchRef,
        session: &mut Session,
        tables: &[Table],
        conflicts: &mut Vec<String>,
    ) -> Result<BTreeSet<u32>> {
        let options = CompareOptions { max_differences: u64::MAX, samples_per_space: 0, include_pages: false };
        let report =
            self.inner.engine.branches().compare(base, head, &options)?;
        let indexes: BTreeSet<u32> = self::tables(session, "'i', 'I'")?.into_iter().map(|t| t.oid).collect();
        let mut changed = BTreeSet::new();
        for space in report.spaces {
            match space.space {
                // The catalogs are compared object by object.
                SpaceKind::Catalog | SpaceKind::Sequences | SpaceKind::BranchMeta => {}
                SpaceKind::Relation(oid) if tables.iter().any(|t| t.oid == oid) => {
                    changed.insert(oid);
                }
                SpaceKind::Relation(oid) if indexes.contains(&oid) => {}
                other => conflicts.push(format!("the branch changed data that cannot be applied ({other:?})")),
            }
        }
        Ok(changed)
    }
}

fn open(db: &Database, branch: &BranchRef) -> Result<Session> {
    let guc = |name: &str, value: &str| (name.to_string(), value.to_string());
    let startup_gucs = vec![
        guc("search_path", ""),
        guc("datestyle", "ISO, YMD"),
        guc("intervalstyle", "postgres"),
        guc("timezone", "UTC"),
        guc("extra_float_digits", "1"),
        guc("bytea_output", "hex"),
    ];
    crate::bootstrap::connect_internal_as(
        db, branch, SessionOptions { startup_gucs, ..SessionOptions::default() },
        pgarbor_catalog::builtin::BOOTSTRAP_SUPERUSER,
    )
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
                oid: oid.parse().map_err(|_| PgError::internal("invalid relation OID"))?,
                sql: format!("{}.{}", quote(&schema), quote(&name)),
                name: format!("{schema}.{name}"),
            }),
            _ => Err(PgError::internal("incomplete pg_class row")),
        })
        .collect()
}

/// Read columns including generated keys, and identify which can be assigned directly.
fn shape(session: &mut Session, table: &Table) -> Result<Shape> {
    let oid = scalar(session, &format!("SELECT {}::pg_catalog.regclass::oid::text", literal(&Some(table.sql.clone()))))?;
    let attributes = query(
        session,
        &format!(
            "SELECT attname::text, attnum::text, attidentity::text, attgenerated::text FROM pg_catalog.pg_attribute \
             WHERE attrelid = {oid} AND attnum > 0 AND NOT attisdropped ORDER BY attnum"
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
    let unique = query(
        session,
        &format!(
            "SELECT indnkeyatts::text, indkey::text FROM pg_catalog.pg_index WHERE indrelid = {oid} \
             AND indisunique AND NOT indisprimary AND indpred IS NULL AND indexprs IS NULL"
        ),
    )?;
    let foreign = query(
        session,
        &format!(
            "SELECT conkey::text, confkey::text FROM pg_catalog.pg_constraint \
             WHERE contype = 'f' AND conrelid = {oid} AND confrelid = {oid}"
        ),
    )?;
    let mut shape = Shape {
        columns: Vec::new(),
        writable: Vec::new(),
        key: Vec::new(),
        unique: Vec::new(),
        identity_always: Vec::new(),
        self_references: Vec::new(),
    };
    let mut numbers = Vec::new();
    for row in attributes {
        let [Some(name), Some(number), identity, generated] = row.as_slice() else {
            return Err(PgError::internal("incomplete pg_attribute row"));
        };
        if key_numbers.contains(number) {
            shape.key.push(shape.columns.len());
        }
        numbers.push(number.clone());
        shape.identity_always.push(identity.as_deref() == Some("a"));
        shape.columns.push(quote(name));
        shape.writable.push(generated.as_deref() == Some(""));
    }
    let positions = |array: &str| -> Result<Vec<usize>> {
        array.trim_matches(['{', '}']).split(',')
            .map(|number| numbers.iter().position(|n| n == number))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| PgError::internal("foreign key names an unknown column"))
    };
    for row in unique {
        let [Some(count), Some(columns)] = row.as_slice() else {
            return Err(PgError::internal("incomplete pg_index row"));
        };
        let count = count.parse().map_err(|_| PgError::internal("indnkeyatts is not a number"))?;
        let columns: Vec<&str> = columns.split_whitespace().take(count).collect();
        shape.unique.push(positions(&columns.join(","))?);
    }
    for row in foreign {
        let [Some(from), Some(to)] = row.as_slice() else {
            return Err(PgError::internal("incomplete pg_constraint row"));
        };
        shape.self_references.push((positions(from)?, positions(to)?));
    }
    Ok(shape)
}

fn read(session: &mut Session, table: &Table, shape: &Shape) -> Result<Rows> {
    // The typed values are written as text here, for faithfully replaying them, alongside the
    // original PK datums for identity.
    let mut columns = shape.columns.clone();
    columns.extend(shape.key.iter().map(|i| shape.columns[*i].clone()));
    let sql = format!("SELECT {} FROM ONLY {}", columns.join(", "), table.sql);
    let Some(StatementResult::Rows { rows: result, columns: desc, .. }) = session.simple_query(&sql)?.pop().map(|o| o.result) else {
        return Err(PgError::internal("query returned no rows result"));
    };
    let key_cols: Vec<KeyColumn> = desc.iter().skip(shape.columns.len())
        .map(|c| KeyColumn::asc(TypeId::new(c.type_oid, c.type_mod))).collect();
    let env = session.env.as_ref().ok_or_else(|| PgError::internal("branch apply query has no catalog environment"))?;
    // A name would be looked up again on the parent, where it can mean another object.
    let values_env = env.clone().with_reg_as_oid();
    let config = crate::guc_derive::io_config(&session.guc)?;
    let io = IoCtx { env: &values_env, config: &config, now: None };
    let types: Vec<TypeId> = desc.iter().map(|c| TypeId::new(c.type_oid, c.type_mod)).collect();
    let mut rows = Rows::new();
    for mut data in result {
        if data.len() != shape.columns.len() + shape.key.len() {
            return Err(PgError::internal("branch apply query has unexpected row width"));
        }
        let keys = data.split_off(shape.columns.len());
        let row: Row = data.iter().zip(&types).map(|(value, &ty)| match value {
            Datum::Null => Ok(None),
            value => pgarbor_types::io::output(&io, ty, value).map(Some),
        }).collect::<Result<_>>()?;
        let key = if shape.key.is_empty() {
            RowIdentity::WholeRow(row.clone())
        } else {
            RowIdentity::Primary(keycodec::encode_key_vec(env, &key_cols, &keys)?)
        };
        rows.entry(key).or_default().push(row);
    }
    rows.values_mut().for_each(|same| same.sort());
    Ok(rows)
}

fn changes(before: &Rows, after: &Rows, shape: &Shape) -> Vec<RowChange> {
    let keys: BTreeSet<&RowIdentity> = before.keys().chain(after.keys()).collect();
    keys.into_iter().filter(|key| before.get(*key) != after.get(*key)).map(|key| {
        let before = before.get(key).and_then(|rows| rows.first().cloned());
        let after = after.get(key).and_then(|rows| rows.first().cloned());
        let key_values = before.as_ref().or(after.as_ref()).map_or_else(Vec::new, |row| {
            shape.key.iter().filter_map(|i| row.get(*i).cloned()).collect()
        });
        RowChange { key: key.clone(), key_values, before, after }
    }).collect()
}

/// `changes` with rows paired by an unchanged, non-null unique key instead of the primary key, so
/// that a changed primary key is replayed as an UPDATE and not as a delete, with its referential
/// actions, and an insert. A row is only paired if every such key pairs it with the same one row.
/// `None` if that pairs the rows as the primary key does.
fn paired_by_unique(shape: &Shape, changes: &[RowChange]) -> Option<Vec<RowChange>> {
    fn values<'a>(row: &'a Row, columns: &[usize]) -> Option<Vec<&'a str>> {
        columns.iter().map(|&i| row.get(i)?.as_deref()).collect()
    }
    // For the old row of each change, the new rows matching it, and the reverse.
    let mut new_rows = vec![BTreeSet::new(); changes.len()];
    let mut old_rows = vec![BTreeSet::new(); changes.len()];
    for columns in &shape.unique {
        let new: HashMap<_, _> = changes.iter().enumerate()
            .filter_map(|(j, c)| Some((values(c.after.as_ref()?, columns)?, j)))
            .collect();
        for (i, change) in changes.iter().enumerate() {
            let found = change.before.as_ref().and_then(|row| values(row, columns));
            if let Some(&j) = found.and_then(|v| new.get(&v)) {
                new_rows[i].insert(j);
                old_rows[j].insert(i);
            }
        }
    }
    let mut to: Vec<Option<usize>> = new_rows.iter()
        .map(|found| found.first().copied().filter(|&j| found.len() == 1 && old_rows[j].len() == 1))
        .collect();
    if to.iter().enumerate().all(|(i, j)| j.is_none_or(|j| i == j)) {
        return None;
    }
    let mut taken: BTreeSet<usize> = to.iter().flatten().copied().collect();
    // The other rows keep the pairs of their primary keys, where both are still free.
    for (i, change) in changes.iter().enumerate() {
        if to[i].is_none() && change.before.is_some() && change.after.is_some() && taken.insert(i) {
            to[i] = Some(i);
        }
    }
    let mut paired = Vec::new();
    for (i, change) in changes.iter().enumerate() {
        if change.before.is_some() {
            let after = to[i].and_then(|j| changes[j].after.clone());
            paired.push(RowChange { after, ..change.clone() });
        }
        if change.after.is_some() && !taken.contains(&i) {
            paired.push(RowChange { before: None, ..change.clone() });
        }
    }
    Some(paired)
}

fn describe_key(shape: &Shape, key: &Row) -> String {
    let names: Vec<&str> = shape.key.iter().filter_map(|&i| shape.columns.get(i).map(String::as_str)).collect();
    let values: Vec<String> = key.iter().map(literal).collect();
    format!("{}) = ({}", names.join(", "), values.join(", "))
}

/// Whether a schema change concerns the table `oid`, one of its columns or one of its constraints.
fn on_table(change: &SchemaChange, oid: u32, base: &CatalogSnapshot, parent: &CatalogSnapshot) -> bool {
    let snap = if change.kind == ChangeKind::Removed { base } else { parent };
    let addr = change.address;
    match addr.class {
        ObjClass::Relation => addr.oid == oid,
        ObjClass::Constraint => snap.constraint(addr.oid).is_some_and(|c| c.table == oid),
        _ => false,
    }
}

/// Whether the text of a value of the type, as written at the fork, still denotes the same value on
/// the parent. Replay goes through text, so a renamed enum label could otherwise name another value,
/// and changed attributes of a composite type would shift its fields. A column keeps its type OID
/// when only the type itself changes, so the table's own definition does not show this.
fn keeps_meaning(base: &CatalogSnapshot, parent: &CatalogSnapshot, type_oid: Oid) -> bool {
    match base.user_type(type_oid) {
        // Built-in types cannot be altered.
        None => true,
        Some(UserTypeRef::TypeArray(element)) => keeps_meaning(base, parent, element),
        Some(UserTypeRef::Type(oid)) => match (base.type_obj(oid), parent.type_obj(oid)) {
            (Some(before), Some(after)) => match (&before.def, &after.def) {
                // Values added on the parent leave the existing ones as they were.
                (TypeDef::Enum { labels: before }, TypeDef::Enum { labels: after }) => {
                    before.iter().all(|b| after.iter().any(|a| a.oid == b.oid && a.label == b.label))
                }
                (TypeDef::Domain { base: before, .. }, TypeDef::Domain { base: after, .. }) => {
                    before == after && keeps_meaning(base, parent, before.oid)
                }
                (TypeDef::Range(before), TypeDef::Range(after)) => {
                    before.subtype == after.subtype && keeps_meaning(base, parent, before.subtype)
                }
                (TypeDef::Multirange { range: before, .. }, TypeDef::Multirange { range: after, .. }) => {
                    before == after && keeps_meaning(base, parent, *before)
                }
                (before, after) => before == after,
            },
            _ => false,
        },
        Some(UserTypeRef::RowType(relation) | UserTypeRef::RowTypeArray(relation)) => {
            let attributes = |snapshot: &CatalogSnapshot| {
                snapshot.relation(relation).map(|r| {
                    r.columns.iter().filter(|c| !c.dropped).map(|c| (c.attnum, c.type_id)).collect::<Vec<_>>()
                })
            };
            let before = attributes(base);
            before.is_some()
                && before == attributes(parent)
                && before.into_iter().flatten().all(|(_, t)| keeps_meaning(base, parent, t.oid))
        }
    }
}

/// The parent's catalog with each role that was renamed since the fork under its old name. An owner
/// or grantee is the same role whatever it is called, so the objects naming it did not change. A role
/// whose old name another role has taken keeps its new one.
fn with_fork_role_names(base: &CatalogSnapshot, parent: &CatalogSnapshot) -> Result<CatalogSnapshot> {
    let mut data = parent.data().clone();
    let mut taken: BTreeSet<String> = data.roles.values().map(|r| r.name.clone()).collect();
    for (oid, role) in data.roles.iter_mut() {
        if let Some(old) = base.role(*oid) {
            if old.name != role.name && taken.insert(old.name.clone()) {
                role.name = old.name.clone();
            }
        }
    }
    CatalogSnapshot::build(parent.version(), data)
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
        ExtObject::BuiltinRelationAcl(_) => ObjClass::Relation,
        ExtObject::TypeAcl(_) => ObjClass::Type,
        ExtObject::OpFamily(_) => ObjClass::OpFamily,
        ExtObject::BuiltinNamed(b) if b.family => ObjClass::OpFamily,
        ExtObject::BuiltinNamed(_) => ObjClass::OpClass,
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
    base: &CatalogSnapshot,
    parent: &CatalogSnapshot,
    conflicts: &mut Vec<String>,
) {
    for change in ours {
        let both = theirs.iter().any(|c| c.object_type == change.object_type && c.name == change.name);
        conflicts.push(format!("{} {} {}", change.object_type, change.name, branch_change(both)));
    }
    for t in changed {
        for column in base.relation(t.table.oid).into_iter().flat_map(|r| &r.columns).filter(|c| !c.dropped) {
            if !keeps_meaning(base, parent, column.type_id.oid) {
                conflicts.push(format!(
                    "type of column {} of table {} changed on the parent while the branch changed its rows",
                    column.name, t.table.name
                ));
            }
        }
        for change in theirs.iter().filter(|c| on_table(c, t.table.oid, base, parent)) {
            conflicts.push(format!(
                "{} {} changed on the parent while the branch changed rows of table {}",
                change.object_type, change.name, t.table.name
            ));
        }
    }
}

fn sequence(session: &mut Session, seq: &Table) -> Result<(i64, bool)> {
    let row = query(session, &format!("SELECT last_value::text, is_called::text FROM {}", seq.sql))?;
    match row.first().map(Vec::as_slice) {
        Some([Some(value), Some(called)]) => Ok((
            value.parse().map_err(|_| PgError::internal("last_value is not a number"))?,
            called.starts_with('t'),
        )),
        _ => Err(PgError::internal("sequence returned no state")),
    }
}

/// INSERT rows together, so self-referencing foreign keys can see every inserted row.
fn insert_statement(t: &TableChanges, after: &[&Row]) -> String {
    let columns: Vec<_> = t.shape.columns.iter().zip(&t.shape.writable).filter_map(|(c, w)| w.then_some(c.as_str())).collect();
    if columns.is_empty() {
        return format!("INSERT INTO {} DEFAULT VALUES", t.table.sql);
    }
    let overriding = if t.shape.identity_always.contains(&true) { " OVERRIDING SYSTEM VALUE" } else { "" };
    let values: Vec<_> = after.iter().map(|row| {
        let values: Vec<_> = row.iter().zip(&t.shape.writable).filter_map(|(v, w)| w.then(|| literal(v))).collect();
        format!("({})", values.join(", "))
    }).collect();
    format!("INSERT INTO {} ({}){overriding} VALUES {}", t.table.sql, columns.join(", "), values.join(", "))
}

/// The condition selecting the parent's row of a change by its primary key.
fn matching(shape: &Shape, change: &RowChange) -> String {
    let terms: Vec<String> = shape.key.iter().zip(&change.key_values)
        .filter_map(|(&i, v)| shape.columns.get(i).map(|c| format!("{c} = {}", literal(v)))).collect();
    terms.join(" AND ")
}

/// OR of the conditions, nested as a balanced tree so that many rows do not nest deeply.
fn any_of(conditions: &[String]) -> String {
    match conditions {
        [one] => format!("({one})"),
        _ => {
            let (left, right) = conditions.split_at(conditions.len() / 2);
            format!("({} OR {})", any_of(left), any_of(right))
        }
    }
}

/// `rows` split into the smallest groups that have to be inserted together: the cycles of the
/// table's references to itself (Tarjan's strongly connected components). A group comes after the
/// groups it refers to.
fn insert_groups<'a>(shape: &Shape, rows: &[&'a Row]) -> Vec<Vec<&'a Row>> {
    let values = |row: &'a Row, columns: &[usize]| -> Option<Vec<&'a str>> {
        columns.iter().map(|&i| row.get(i)?.as_deref()).collect()
    };
    let mut references = vec![Vec::new(); rows.len()];
    for (from, to) in &shape.self_references {
        let targets: HashMap<_, _> =
            rows.iter().enumerate().filter_map(|(i, row)| Some((values(row, to)?, i))).collect();
        for (i, row) in rows.iter().enumerate() {
            if let Some(&target) = values(row, from).and_then(|v| targets.get(&v)) {
                references[i].push(target);
            }
        }
    }
    // Iterative, since a chain of rows can be arbitrarily long.
    let mut index = vec![None; rows.len()];
    let mut low = vec![0; rows.len()];
    let mut open = vec![false; rows.len()];
    let (mut stack, mut groups, mut next) = (Vec::new(), Vec::new(), 0);
    for root in 0..rows.len() {
        let mut visit = vec![(root, 0)];
        while let Some((node, edge)) = visit.pop() {
            if edge == 0 {
                if index[node].is_some() {
                    continue;
                }
                index[node] = Some(next);
                low[node] = next;
                next += 1;
                stack.push(node);
                open[node] = true;
            }
            if let Some(&target) = references[node].get(edge) {
                visit.push((node, edge + 1));
                match index[target] {
                    None => visit.push((target, 0)),
                    Some(at) if open[target] => low[node] = low[node].min(at),
                    Some(_) => {}
                }
                continue;
            }
            if index[node] == Some(low[node]) {
                let mut group = Vec::new();
                while let Some(member) = stack.pop() {
                    open[member] = false;
                    group.push(rows[member]);
                    if member == node {
                        break;
                    }
                }
                group.reverse();
                groups.push(group);
            }
            if let Some(&(parent, _)) = visit.last() {
                low[parent] = low[parent].min(low[node]);
            }
        }
    }
    groups
}

/// Whether an UPDATE cannot carry `change`, as it gives an identity column a new value.
fn reassigns_identity(shape: &Shape, change: &RowChange) -> bool {
    let (Some(before), Some(after)) = (&change.before, &change.after) else { return false };
    shape.identity_always.iter().zip(before.iter().zip(after)).any(|(always, (old, new))| *always && old != new)
}

/// One UPDATE or DELETE carrying a change to the parent.
fn statement(t: &TableChanges, change: &RowChange) -> Result<String> {
    let columns = &t.shape.columns;
    let matching = || matching(&t.shape, change);
    match (&change.before, &change.after) {
        (_, None) => Ok(format!("DELETE FROM ONLY {} WHERE {}", t.table.sql, matching())),
        (None, Some(row)) => Ok(insert_statement(t, &[row])),
        (Some(before), Some(after)) => {
            let set: Vec<String> = columns.iter().zip(&t.shape.writable).zip(before.iter().zip(after))
                .filter(|((_, writable), (old, new))| **writable && old != new)
                .map(|((c, _), (_, new))| format!("{c} = {}", literal(new))).collect();
            if set.is_empty() {
                return Err(PgError::internal("branch row differs with no writable column changes"));
            }
            Ok(format!("UPDATE ONLY {} SET {} WHERE {}", t.table.sql, set.join(", "), matching()))
        }
    }
}

/// One statement of the replay, with what it takes to run it together with others.
struct Pending<'a> {
    sql: String,
    table: &'a TableChanges,
    /// The change of a row the parent already has; `None` for inserted rows.
    old: Option<&'a RowChange>,
    /// The rows of an INSERT that can still be split into `insert_groups`.
    rows: Vec<&'a Row>,
}

/// Run one statement under a savepoint. The inner error is an integrity constraint violation
/// (class 23), after which the transaction is as it was before the statement.
fn attempt(target: &mut Session, sql: &str) -> Result<std::result::Result<(), PgError>> {
    target.simple_query("SAVEPOINT pgarbor_apply")?;
    let outcome = match target.simple_query(sql) {
        Ok(_) => Ok(()),
        Err(e) if e.sqlstate.0.starts_with(b"23") => {
            target.simple_query("ROLLBACK TO SAVEPOINT pgarbor_apply")?;
            Err(e)
        }
        Err(e) => return Err(e),
    };
    target.simple_query("RELEASE SAVEPOINT pgarbor_apply")?;
    Ok(outcome)
}

/// A single statement reaching the final state of `pending`: it deletes the old row of every
/// delete and update, then inserts the updated and inserted rows, possibly into several tables. Constraints checked at the end of
/// a statement see only that state, as for rows referring to each other, and no unique value is
/// taken while another row still holds it, as when rows swapped values. The caller's comparison
/// of the parent's rows refuses any referential action the deletes may have fired.
fn replace_together(pending: &[Pending]) -> Option<String> {
    let mut old: BTreeMap<u32, (&TableChanges, Vec<String>)> = BTreeMap::new();
    let mut updated: BTreeMap<u32, (&TableChanges, Vec<&Row>)> = BTreeMap::new();
    let mut inserts = Vec::new();
    for p in pending {
        let Some(change) = p.old else {
            inserts.push(p.sql.clone());
            continue;
        };
        let oid = p.table.table.oid;
        old.entry(oid).or_insert_with(|| (p.table, Vec::new())).1.push(matching(&p.table.shape, change));
        if let Some(row) = &change.after {
            updated.entry(oid).or_insert_with(|| (p.table, Vec::new())).1.push(row);
        }
    }
    // A lone insert without deletes is the statement that already failed.
    if old.is_empty() && inserts.len() < 2 {
        return None;
    }
    inserts.extend(updated.values().map(|(t, rows)| insert_statement(t, rows)));
    let mut ctes: Vec<String> = old.values().enumerate().map(|(n, (t, rows))| {
        format!("d{n} AS (DELETE FROM ONLY {} WHERE {} RETURNING 1)", t.table.sql, any_of(rows))
    }).collect();
    // A data-modifying CTE runs when first read and the unread ones last, so reading every delete
    // in the main query puts all of them before the inserts.
    let counts: Vec<String> = (0..ctes.len()).map(|n| format!("(SELECT count(*) FROM d{n})")).collect();
    ctes.extend(inserts.iter().enumerate().map(|(n, sql)| format!("i{n} AS ({sql} RETURNING 1)")));
    let result = if counts.is_empty() { "1".to_owned() } else { counts.join(", ") };
    Some(format!("WITH {} SELECT {result}", ctes.join(", ")))
}

/// Run all row changes, deletes first. A statement that violates a constraint is retried after the
/// others, so that rows referring to each other can go in any order. When a whole pass makes no
/// progress, each table's INSERT is split into `insert_groups`, so that a row waiting for another
/// table does not hold back the rest; when nothing is left to split, the remaining changes run as
/// one statement; if that fails too, the error is reported.
/// Write the branch's changes to the parent and compare its rows with `expected`, adding a conflict
/// for each table that differs. Deletes run first, freeing the values that other changes take. A
/// delete's referential action can then remove or rewrite a row the branch had already moved away,
/// so if that order fails, the changes are replayed with the deletes held back until the other
/// changes are stuck, and then `release`d. If neither works, both orders are tried again with the
/// rows `paired_by_unique`, which turns changes of primary keys into updates.
fn replay(
    target: &mut Session,
    changed: &[TableChanges],
    expected: &BTreeMap<u32, (Table, Shape, Rows)>,
    report: &mut ApplyReport,
) -> Result<()> {
    let run = |target: &mut Session, changed: &[TableChanges], deletes_last| -> Result<ApplyReport> {
        let mut outcome = report.clone();
        write(target, changed, &mut outcome, deletes_last)?;
        target.simple_query("SET CONSTRAINTS ALL IMMEDIATE")?;
        for (table, shape, rows) in expected.values() {
            if read(target, table, shape)? != *rows {
                outcome.conflicts.push(format!(
                    "applying the changes would also change other rows of table {} (a referential action, for example)",
                    table.name
                ));
            }
        }
        Ok(outcome)
    };
    target.simple_query("SAVEPOINT pgarbor_replay")?;
    let mut outcome = run(target, changed, false);
    let retry = match &outcome {
        Ok(first) => !first.conflicts.is_empty(),
        Err(e) => e.sqlstate.0.starts_with(b"23"),
    };
    if retry {
        let mut any_paired = false;
        let paired: Vec<TableChanges> = changed.iter().map(|t| {
            let changes = paired_by_unique(&t.shape, &t.changes);
            any_paired |= changes.is_some();
            TableChanges { changes: changes.unwrap_or_else(|| t.changes.clone()), ..t.clone() }
        }).collect();
        let mut attempts = vec![(changed, true)];
        if any_paired {
            attempts.extend([(&paired[..], false), (&paired[..], true)]);
        }
        for (changes, deletes_last) in attempts {
            target.simple_query("ROLLBACK TO SAVEPOINT pgarbor_replay")?;
            match run(target, changes, deletes_last) {
                Ok(next) if next.conflicts.is_empty() => {
                    outcome = Ok(next);
                    break;
                }
                // Nothing works: report what the first order found.
                Ok(_) => {}
                Err(e) if e.sqlstate.0.starts_with(b"23") => {}
                Err(e) => return Err(e),
            }
        }
    }
    *report = outcome?;
    Ok(())
}

fn write(target: &mut Session, changed: &[TableChanges], report: &mut ApplyReport, deletes_last: bool) -> Result<()> {
    let mut pending = Vec::new();
    // Deletes held back until nothing else makes progress.
    let mut held = Vec::new();
    let order: [fn(&RowChange) -> bool; 2] =
        [|c| c.after.is_none(), |c| c.before.is_some() && c.after.is_some()];
    for (pass, wanted) in order.iter().enumerate() {
        for t in changed {
            for change in t.changes.iter().filter(|c| wanted(c)) {
                let mut p = Pending { sql: String::new(), table: t, old: Some(change), rows: Vec::new() };
                p.sql = if reassigns_identity(&t.shape, change) {
                    // Delete and insert the row in one statement, keeping references to it valid.
                    replace_together(std::slice::from_ref(&p))
                        .ok_or_else(|| PgError::internal("changed row cannot be replaced"))?
                } else {
                    statement(t, change)?
                };
                if pass == 0 {
                    report.deleted += 1;
                    if deletes_last { held.push(p) } else { pending.push(p) }
                } else {
                    report.updated += 1;
                    pending.push(p);
                }
            }
        }
    }
    for t in changed {
        let inserted: Vec<_> = t.changes.iter().filter(|c| c.before.is_none()).filter_map(|c| c.after.as_ref()).collect();
        report.inserted += inserted.len() as u64;
        let insert = |sql| Pending { sql, table: t, old: None, rows: Vec::new() };
        if t.shape.writable.iter().any(|w| *w) {
            if !inserted.is_empty() {
                pending.push(Pending { sql: insert_statement(t, &inserted), table: t, old: None, rows: inserted });
            }
        } else {
            pending.extend(inserted.iter().map(|row| insert(insert_statement(t, &[*row]))));
        }
    }
    report.changes.extend(pending.iter().chain(&held).map(|p| p.sql.clone()));
    while !pending.is_empty() || !held.is_empty() {
        if pending.is_empty() {
            release(target, &mut held, &mut pending)?;
            continue;
        }
        let before = pending.len();
        let mut failed = Vec::new();
        let mut first_error = None;
        for p in pending {
            if let Err(e) = attempt(target, &p.sql)? {
                first_error.get_or_insert(e);
                failed.push(p);
            }
        }
        if failed.len() < before {
            pending = failed;
            continue;
        }
        let mut split = false;
        pending = Vec::new();
        for p in failed {
            let groups = if p.rows.is_empty() { Vec::new() } else { insert_groups(&p.table.shape, &p.rows) };
            if groups.len() > 1 {
                split = true;
                let table = p.table;
                pending.extend(groups.into_iter().map(|rows| Pending {
                    sql: insert_statement(table, &rows),
                    table,
                    old: None,
                    rows: Vec::new(),
                }));
            } else {
                pending.push(p);
            }
        }
        if !split {
            if !held.is_empty() {
                release(target, &mut held, &mut pending)?;
                continue;
            }
            let together = match replace_together(&pending) {
                Some(sql) => attempt(target, &sql)?.is_ok(),
                None => false,
            };
            if !together {
                return Err(first_error.unwrap_or_else(|| PgError::internal("no row change could be applied")));
            }
            break;
        }
    }
    Ok(())
}

/// Let some of the `held` deletes run, as the `pending` statements are stuck or done. Only deletes
/// whose referential actions leave every row still to be updated as it is run here: what they free
/// can be enough for that row to move away before the other deletes run. They run as one statement
/// if possible, so that no referential action can rewrite the key of a row another of them has yet
/// to delete, and one by one otherwise. Without such a delete, all of the held ones join `pending`.
fn release<'a>(target: &mut Session, held: &mut Vec<Pending<'a>>, pending: &mut Vec<Pending<'a>>) -> Result<()> {
    let mut waiting: BTreeMap<u32, (&TableChanges, Vec<String>)> = BTreeMap::new();
    for p in pending.iter() {
        if let Some(change) = p.old.filter(|c| c.after.is_some()) {
            let rows = waiting.entry(p.table.table.oid).or_insert_with(|| (p.table, Vec::new()));
            rows.1.push(matching(&p.table.shape, change));
        }
    }
    // What the waiting rows hold now. A delete that changes any of it has removed or rewritten one.
    let mut unmoved = Vec::new();
    for (t, rows) in waiting.values() {
        let read = format!(
            "SELECT coalesce(string_agg(ROW(pgarbor_row.*)::text, ',' ORDER BY ROW(pgarbor_row.*)::text), '') \
             FROM ONLY {} AS pgarbor_row WHERE {}",
            t.table.sql, any_of(rows)
        );
        let held_values = scalar(target, &read)?;
        unmoved.push((read, held_values));
    }
    // Run `sql`, and undo it unless it succeeds and leaves the waiting rows alone.
    let run_safely = |target: &mut Session, sql: &str| -> Result<bool> {
        target.simple_query("SAVEPOINT pgarbor_release")?;
        let mut safe = attempt(target, sql)?.is_ok();
        for (read, values) in &unmoved {
            safe = safe && scalar(target, read)? == *values;
        }
        if !safe {
            target.simple_query("ROLLBACK TO SAVEPOINT pgarbor_release")?;
        }
        target.simple_query("RELEASE SAVEPOINT pgarbor_release")?;
        Ok(safe)
    };
    if let Some(together) = replace_together(held) {
        if run_safely(target, &together)? {
            held.clear();
            return Ok(());
        }
    }
    let before = held.len();
    let mut kept = Vec::new();
    for delete in std::mem::take(held) {
        if !run_safely(target, &delete.sql)? {
            kept.push(delete);
        }
    }
    if kept.len() == before {
        pending.append(&mut kept);
    }
    *held = kept;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{open, scalar, BranchRef, CreateSource, Frozen, SqlState, StatementResult};
    use pgarbor_types::Datum;
    use crate::database::Database;
    use crate::types::OpenOptions;

    #[test]
    fn freezing_and_the_target_session_follow_branch_ids_not_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::create(dir.path().join("ids.pga"), OpenOptions::default()).expect("create");
        let run = |branch: &str, sql: &str| {
            db.connect(Some(branch), Default::default()).expect("connect").simple_query(sql).expect("run");
        };
        let get = |name: &str| db.inner.engine.branches().get(&BranchRef::name(name)).expect("branch");
        run("main", "CREATE TABLE t (id int PRIMARY KEY)");
        db.create_branch("p", "main").expect("branch");
        db.create_branch("other", "main").expect("branch");
        run("other", "INSERT INTO t VALUES (2)");
        let mut frozen = Frozen { db: &db, ids: Vec::new() };

        // Deleted and recreated from another parent after its record was read.
        db.create_branch("feat", "p").expect("branch");
        let record = get("feat");
        db.delete_branch("feat", false).expect("delete");
        db.create_branch("feat", "other").expect("branch");
        assert!(frozen.fork_and_head(&record).is_err());

        // Reset onto another branch after its record was read.
        let record = get("feat");
        let target = pgarbor_branches::ResetTarget::Branch(BranchRef::name("p"));
        db.reset_branch("feat", target, true).expect("reset");
        let error = frozen.fork_and_head(&record).expect_err("reset");
        assert_eq!(error.sqlstate, SqlState::SERIALIZATION_FAILURE);

        // The parent is renamed and another branch takes its name.
        let parent = get("p").id;
        db.rename_branch("p", "renamed").expect("rename");
        db.create_branch("p", "other").expect("branch");
        let mut session = open(&db, &BranchRef::Id(parent)).expect("open");
        assert_eq!(scalar(&mut session, "SELECT count(*)::text FROM public.t").expect("count"), "0");
    }

    #[test]
    fn temporary_branches_are_cleaned_up_by_id_not_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::create(dir.path().join("temp.pga"), OpenOptions::default()).expect("create");
        let branches = db.inner.engine.branches();
        let mut frozen = Frozen { db: &db, ids: Vec::new() };
        let temporary = frozen.create(CreateSource::Branch(BranchRef::name("main"))).expect("branch");
        let name = branches.get(&temporary).expect("temporary").name;
        db.rename_branch(&name, "renamed").expect("rename");
        db.create_branch(&name, "main").expect("replacement");
        drop(frozen);
        assert!(branches.get(&BranchRef::name(&name)).expect("replacement").is_active());
        assert!(branches.get(&BranchRef::name("renamed")).is_err());
    }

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

    #[test]
    fn applies_aclitem_values_by_their_role_oids() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::create(dir.path().join("acl.pga"), OpenOptions::default()).expect("create");
        let run = |branch: &str, sql: &str| {
            db.connect(Some(branch), Default::default()).expect("connect").simple_query(sql).expect("run")
        };
        run("main", "CREATE ROLE reader; CREATE TABLE t (id int PRIMARY KEY, a aclitem, l aclitem[])");
        db.create_branch("feat", "main").expect("branch");
        run("feat", "INSERT INTO t VALUES (1, 'reader=r/postgres', '{reader=r/postgres,=r/reader}')");
        assert!(db.apply_branch("feat", false).expect("apply").applied);
        let mut result = run("main", "SELECT a::text, l::text FROM t");
        let Some(StatementResult::Rows { rows, .. }) = result.pop().map(|o| o.result) else { panic!("rows") };
        assert_eq!(rows, vec![vec![Datum::text("reader=r/postgres"), Datum::text("{reader=r/postgres,=r/reader}")]]);
    }

    #[test]
    fn applies_inserts_that_refer_to_each_other_across_tables() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::create(dir.path().join("cycle.pga"), OpenOptions::default()).expect("create");
        let run = |branch: &str, sql: &str| {
            db.connect(Some(branch), Default::default()).expect("connect").simple_query(sql).expect("run");
        };
        run("main", "CREATE TABLE a (id int PRIMARY KEY, b int); \
            CREATE TABLE b (id int PRIMARY KEY, a int REFERENCES a); ALTER TABLE a ADD FOREIGN KEY (b) REFERENCES b");
        db.create_branch("feat", "main").expect("branch");
        run("feat", "INSERT INTO a VALUES (1, NULL); INSERT INTO b VALUES (1, 1); UPDATE a SET b = 1");
        let report = db.apply_branch("feat", false).expect("apply");
        assert!(report.applied, "{:?}", report.conflicts);
        assert_eq!(report.inserted, 2);
    }

    #[test]
    fn inserts_that_depend_on_another_table_do_not_hold_back_the_rest_of_their_batch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::create(dir.path().join("order.pga"), OpenOptions::default()).expect("create");
        let run = |branch: &str, sql: &str| {
            db.connect(Some(branch), Default::default()).expect("connect").simple_query(sql).expect("run");
        };
        run("main", "CREATE TABLE a (id int PRIMARY KEY, b int, peer int REFERENCES a); \
            CREATE TABLE b (id int PRIMARY KEY, a int REFERENCES a); ALTER TABLE a ADD FOREIGN KEY (b) REFERENCES b");
        db.create_branch("feat", "main").expect("branch");
        run("feat", "INSERT INTO a VALUES (1, NULL, NULL); INSERT INTO b VALUES (1, 1); INSERT INTO a VALUES (2, 1, NULL); \
            INSERT INTO a VALUES (3, NULL, NULL), (4, NULL, 3); UPDATE a SET peer = 4 WHERE id = 3; \
            INSERT INTO a VALUES (5, 1, 3)");
        let report = db.apply_branch("feat", false).expect("apply");
        assert!(report.applied, "{:?}", report.conflicts);
        assert_eq!(report.inserted, 6);
    }

    #[test]
    fn refuses_rows_whose_types_changed_their_meaning_on_the_parent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::create(dir.path().join("types.pga"), OpenOptions::default()).expect("create");
        let run = |branch: &str, sql: &str| {
            db.connect(Some(branch), Default::default()).expect("connect").simple_query(sql).expect("run");
        };
        run("main", "CREATE TYPE e AS ENUM ('a', 'b'); CREATE DOMAIN d AS e[]; CREATE TYPE c AS (x d, y int); \
            CREATE TABLE plain (id int PRIMARY KEY, v e); CREATE TABLE nested (id int PRIMARY KEY, v c[])");
        db.create_branch("added", "main").expect("branch");
        db.create_branch("swapped", "main").expect("branch");
        for branch in ["added", "swapped"] {
            run(branch, "INSERT INTO plain VALUES (1, 'a'); INSERT INTO nested VALUES (1, ARRAY[ROW('{a}', 1)::c])");
        }
        // A new value leaves the old ones alone.
        run("main", "ALTER TYPE e ADD VALUE 'z'");
        let report = db.apply_branch("added", true).expect("dry run");
        assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);

        run("main", "ALTER TYPE e RENAME VALUE 'a' TO 't'; ALTER TYPE e RENAME VALUE 'b' TO 'a'; \
            ALTER TYPE e RENAME VALUE 't' TO 'b'");
        let report = db.apply_branch("swapped", false).expect("apply");
        assert!(!report.applied);
        for table in ["public.plain", "public.nested"] {
            let expected = format!("type of column v of table {table} changed on the parent");
            assert!(report.conflicts.iter().any(|c| c.starts_with(&expected)), "{:?}", report.conflicts);
        }
    }

    #[test]
    fn a_role_renamed_on_the_parent_does_not_change_the_tables_it_owns() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::create(dir.path().join("owner.pga"), OpenOptions::default()).expect("create");
        let run = |branch: &str, sql: &str| {
            let mut session = db.session(branch, Default::default()).expect("session");
            session.simple_query(sql).expect("query");
        };
        run("main", "CREATE ROLE app; CREATE TABLE t(id int PRIMARY KEY); ALTER TABLE t OWNER TO app");
        db.create_branch("work", "main").expect("branch");
        run("work", "INSERT INTO t VALUES (1)");
        run("main", "ALTER ROLE app RENAME TO service");
        let report = db.apply_branch("work", false).expect("apply");
        assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
        assert!(report.applied);
    }
}
