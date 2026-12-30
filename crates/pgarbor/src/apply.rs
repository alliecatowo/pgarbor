//! Apply the row and sequence changes a branch made since its fork point to the branch it was
//! forked from. The rules are in `contracts/amendments/pgarbor-branches-apply.md`.
//!
//! The fork point and the branch head are frozen as two temporary branches. All writes happen in one
//! transaction on the parent, which holds EXCLUSIVE locks on its tables, and are committed only if
//! the tables of the parent then hold exactly their previous rows plus the changes of the branch.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

use pgarbor_branches::{
    BranchRecord, BranchRef, CompareOptions, CreateOptions, CreateSource, DeleteOptions, ForkStatus,
    SpaceKind, POSTGRES_DATABASE_OID,
};
use pgarbor_catalog::diff::{diff_schemas, SchemaChange};
use pgarbor_catalog::model::{ObjClass, Persistence, RelKind};
use pgarbor_common::{stack, BranchId, PgError, Result, SqlState};
use pgarbor_core::sequence::{SequenceMerge, SequenceParams};

use crate::database::Database;
use crate::session::Session;

#[path = "apply_inspect.rs"]
mod apply_inspect;
#[path = "apply_replay.rs"]
mod apply_replay;

use self::apply_inspect::{
    branch_change, changes, describe_key, literal, on_table, open, other_changes, read,
    same_schema, scalar, schema_conflicts, sequence, shape, tables, with_fork_role_names,
};
use self::apply_replay::replay;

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
pub(super) type Row = Vec<Option<String>>;
/// Pair primary keys by the same typed encoding the unique index uses. Tables without a key
/// still compare whole rows, as their changes cannot be replayed safely.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum RowIdentity {
    Primary(Vec<u8>),
    WholeRow(Row),
}
pub(super) type Rows = BTreeMap<RowIdentity, Vec<Row>>;

#[derive(Clone, Debug)]
pub(super) struct Table {
    pub(super) oid: u32,
    /// `schema.name` as in the schema diff.
    pub(super) name: String,
    /// Quoted and schema-qualified.
    pub(super) sql: String,
}

#[derive(Clone, Debug)]
pub(super) struct Shape {
    pub(super) columns: Vec<String>,
    /// Whether a column can be written directly (generated columns are read but not assigned).
    pub(super) writable: Vec<bool>,
    /// Positions of the primary key columns in `columns`; empty without a primary key.
    pub(super) key: Vec<usize>,
    /// Positions of the columns of each other unique index over plain columns and all rows.
    pub(super) unique: Vec<Vec<usize>>,
    /// Whether a column is `GENERATED ALWAYS AS IDENTITY`: an INSERT can supply its value with
    /// OVERRIDING SYSTEM VALUE, but no UPDATE can assign it.
    pub(super) identity_always: Vec<bool>,
    /// Foreign keys from this table to itself: referencing and referenced positions in `columns`.
    pub(super) self_references: Vec<(Vec<usize>, Vec<usize>)>,
}

#[derive(Clone, Debug)]
pub(super) struct RowChange {
    pub(super) key: RowIdentity,
    pub(super) key_values: Row,
    pub(super) before: Option<Row>,
    pub(super) after: Option<Row>,
}

#[derive(Clone)]
pub(super) struct TableChanges {
    pub(super) table: Table,
    pub(super) shape: Shape,
    pub(super) changes: Vec<RowChange>,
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
                Err(e) if e.sqlstate == SqlState::SERIALIZATION_FAILURE => report.conflicts.push(e.into_inner().message),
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

#[cfg(test)]
mod tests {
    use super::{open, scalar, BranchRef, CreateSource, Frozen, SqlState};
    use crate::types::StatementResult;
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
