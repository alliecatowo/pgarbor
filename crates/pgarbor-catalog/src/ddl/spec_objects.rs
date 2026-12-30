//! Object, role, privilege, follow-up, and expression-rewrite DDL specifications.
//! Re-exported from `crate::ddl::spec`.

use super::{ColumnSpec, SequenceOptions};
use crate::model::*;
use pgarbor_common::Oid;
use pgarbor_types::TypeId;

/// CREATE [OR REPLACE] [MATERIALIZED] VIEW.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct ViewSpec {
    pub namespace: Oid,
    pub name: String,
    pub owner: Oid,
    /// Output columns (names after any column-alias list, types after analysis).
    pub columns: Vec<ColumnSpec>,
    /// `pg_get_viewdef` text + dependencies (relations, columns, functions, types referenced).
    pub query: StoredExpr,
    pub or_replace: bool,
    pub materialized: bool,
    /// Materialized views: `USING name`, a table access method.
    pub access_method: Option<String>,
    /// Materialized views: `TABLESPACE name`.
    pub tablespace: Option<String>,
    /// Materialized views: false for `WITH NO DATA`.
    pub populated: bool,
    /// `WITH (security_barrier=true)` etc.
    pub options: Vec<String>,
    /// `WITH [LOCAL|CASCADED] CHECK OPTION`.
    pub check_option: Option<String>,
    pub if_not_exists: bool,
}

/// CREATE SEQUENCE.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct CreateSequenceSpec {
    pub namespace: Oid,
    pub name: String,
    pub owner: Oid,
    pub persistence: Persistence,
    pub options: SequenceOptions,
    /// `OWNED BY table.column` (checked: same owner and schema, 55000).
    pub owned_by: Option<(Oid, i16)>,
    pub if_not_exists: bool,
}

/// CREATE TYPE ... AS ENUM.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateEnumSpec {
    pub namespace: Oid,
    pub name: String,
    pub owner: Oid,
    pub labels: Vec<String>,
}

/// One domain constraint.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct DomainConstraintSpec {
    pub name: Option<String>,
    pub expr: StoredExpr,
    pub not_valid: bool,
}

/// CREATE DOMAIN.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct CreateDomainSpec {
    pub namespace: Oid,
    pub name: String,
    pub owner: Oid,
    pub base: TypeId,
    pub collation: Option<Oid>,
    pub default: Option<StoredExpr>,
    /// `NOT NULL` (optionally named).
    pub not_null: Option<Option<String>>,
    pub checks: Vec<DomainConstraintSpec>,
    pub ndims: i32,
}

/// CREATE TYPE name AS (attributes).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct CreateCompositeSpec {
    pub namespace: Oid,
    pub name: String,
    pub owner: Oid,
    /// Only `name`, `type_id`, `collation` are used.
    pub attributes: Vec<ColumnSpec>,
}

/// CREATE ROLE / USER / GROUP.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateRoleSpec {
    pub name: String,
    pub superuser: bool,
    pub inherit: bool,
    pub create_role: bool,
    pub create_db: bool,
    pub can_login: bool,
    pub replication: bool,
    pub bypass_rls: bool,
    pub conn_limit: i32,
    /// Already-hashed verifier (`SCRAM-SHA-256$...` or `md5...`); None = no password. The catalog
    /// rejects anything else (22023 `password is not hashed`: PGArbor-specific guard).
    pub password: Option<String>,
    pub valid_until: Option<i64>,
    /// `IN ROLE a, b` (make the new role a member of these). OID 0 names the role being created.
    pub in_roles: Vec<Oid>,
    /// `ROLE a, b` (make these members of the new role). OID 0 names the role being created.
    pub members: Vec<Oid>,
    /// `ADMIN a, b` (members WITH ADMIN OPTION).
    pub admins: Vec<Oid>,
    /// What `createrole_self_grant` asks for: a creator who is not a superuser also grants the role to
    /// itself, with these options.
    pub self_grant: Option<SelfGrant>,
}

/// The options that `createrole_self_grant` lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelfGrant {
    pub inherit: bool,
    pub set: bool,
}

impl CreateRoleSpec {
    /// PG defaults: NOSUPERUSER INHERIT NOCREATEROLE NOCREATEDB NOLOGIN NOREPLICATION NOBYPASSRLS,
    /// CONNECTION LIMIT -1.
    pub fn new(name: impl Into<String>) -> CreateRoleSpec {
        CreateRoleSpec {
            name: name.into(),
            superuser: false,
            inherit: true,
            create_role: false,
            create_db: false,
            can_login: false,
            replication: false,
            bypass_rls: false,
            conn_limit: -1,
            password: None,
            valid_until: None,
            in_roles: Vec::new(),
            members: Vec::new(),
            admins: Vec::new(),
            self_grant: None,
        }
    }
}

/// ALTER ROLE changes (`None` = unchanged).
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoleChanges {
    pub superuser: Option<bool>,
    pub inherit: Option<bool>,
    pub create_role: Option<bool>,
    pub create_db: Option<bool>,
    pub can_login: Option<bool>,
    pub replication: Option<bool>,
    pub bypass_rls: Option<bool>,
    pub conn_limit: Option<i32>,
    /// `Some(None)` = `PASSWORD NULL`.
    pub password: Option<Option<String>>,
    pub valid_until: Option<Option<i64>>,
    /// `ALTER ROLE r USER m, ...` and `ALTER GROUP g ADD | DROP USER m, ...`.
    pub members: Option<RoleMembersChange>,
}

/// Members that `ALTER ROLE` or `ALTER GROUP` adds or drops. Their names are looked up after the check that
/// the user may change the role (PG `AlterRole`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleMembersChange {
    pub drop: bool,
    pub members: Vec<String>,
}

/// Privilege request set.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrivilegeSet {
    /// `ALL [PRIVILEGES]`: every privilege applicable to the object kind.
    All,
    /// Explicit `acl_mode` bits.
    Bits(u32),
}

/// Target of GRANT/REVOKE.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrantTarget {
    /// One object (table/view/sequence/function/schema/type/database ...). Columns: see
    /// `GrantSpec::columns`.
    Object(ObjectAddress),
    AllTablesInSchema(Oid),
    AllSequencesInSchema(Oid),
    AllFunctionsInSchema(Oid),
    /// A large object; it has no `ObjectAddress` class.
    LargeObject(Oid),
    /// A configuration parameter, by its [`crate::acl::parameter_acl_name`]. The caller has checked that a
    /// GRANT names a parameter that exists or a valid custom name.
    Parameter(String),
}

/// GRANT / REVOKE privileges.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantSpec {
    pub target: GrantTarget,
    pub privileges: PrivilegeSet,
    /// Grantee role OIDs; `0` = PUBLIC.
    pub grantees: Vec<Oid>,
    /// `WITH GRANT OPTION` (GRANT) / `GRANT OPTION FOR` (REVOKE).
    pub grant_option: bool,
    /// Role issuing the grant (`GRANTED BY`, default current user; ownership-implied grants are
    /// recorded with the owner as grantor, PG `select_best_grantor`).
    pub grantor: Oid,
    /// `GRANT SELECT (a, b) ON t`: column attnums (empty = whole object).
    pub columns: Vec<i16>,
    /// REVOKE ... CASCADE.
    pub cascade: bool,
}

/// `GRANT role TO member` / `REVOKE role FROM member`.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MembershipSpec {
    pub role: Oid,
    pub member: Oid,
    pub grantor: Oid,
    /// None = ADMIN not specified (a new row gets false; an existing row keeps its value).
    pub admin_option: Option<bool>,
    /// None = default (inherit = the member's `rolinherit`).
    pub inherit_option: Option<bool>,
    /// None = SET not specified (a new row gets true; an existing row keeps its value).
    pub set_option: Option<bool>,
}

/// The option a `REVOKE <option> OPTION FOR role FROM member` clears. The membership itself stays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MembershipOption {
    Admin,
    Inherit,
    Set,
}

/// What to do about stored data, reported to the executor after DDL (`DdlOutcome::follow_ups`).
/// The catalog never touches relation data keys or sequence state (spaces it does not own).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FollowUp {
    /// Populate a NEW index of a table that may already hold rows. Uniqueness failure -> 23505
    /// `could not create unique index "i"` + DETAIL `Key (a)=(1) is duplicated.` (exec).
    BuildIndex { index: Oid, table: Oid },
    /// SET NOT NULL / ADD PRIMARY KEY on existing rows: scan for NULLs; violation -> 23502
    /// `column "a" of relation "t" contains null values`.
    ValidateNotNull { table: Oid, attnum: i16 },
    /// ADD CHECK (not NOT VALID) on existing rows -> 23514 `check constraint "c" of relation "t" is violated by some row`.
    ValidateCheck { table: Oid, constraint: Oid },
    /// ADD FOREIGN KEY (not NOT VALID) -> 23503 `insert or update on table "t" violates foreign key constraint "c"`.
    ValidateForeignKey { table: Oid, constraint: Oid },
    /// DETACH PARTITION from a referenced table: no row of `table` may still point into the
    /// `departed` partition, called `partition`. `name` is the constraint PostgreSQL reports for it and
    /// `referencing` the table it was declared on.
    CheckPartitionRemoval { table: Oid, constraint: Oid, departed: Oid, partition: String, name: String, referencing: String },
    /// Rewrite every row of the table (ALTER COLUMN TYPE with a real conversion, ADD COLUMN with a
    /// volatile default, STORED generated column added/changed) then rebuild all indexes.
    RewriteTable { table: Oid },
    /// ALTER TABLE / MATERIALIZED VIEW SET ACCESS METHOD changed the access method of a relation with
    /// storage: PG's `AT_REWRITE_ACCESS_METHOD` (8), which fires a `table_rewrite` event. The rows
    /// themselves are not moved (storage is the same for every access method).
    RewriteAccessMethod { table: Oid },
    /// Delete all data keys of this relation or index OID (DROP TABLE/INDEX/MATERIALIZED VIEW).
    DropRelationData { relation: Oid },
    /// A table, index or function was dropped: its cumulative statistics go when the drop commits.
    DropStats { function: bool, oid: Oid },
    /// Create sequence state (`pgarbor_core::sequence::store::create`) for the sequence definition.
    CreateSequenceState { sequence: Oid },
    /// Drop sequence state.
    DropSequenceState { sequence: Oid },
    /// ALTER SEQUENCE ... RESTART [WITH n]: set state so the next `nextval` returns `value`.
    RestartSequence { sequence: Oid, value: i64 },
    /// REFRESH MATERIALIZED VIEW / WITH DATA: (re)populate the matview from its query.
    PopulateMatView { relation: Oid },
    /// The command fails with this error where PostgreSQL raises it, in the pass over the data (phase 3 of ALTER
    /// TABLE): 0A000 `cannot alter table "t" because column "u.c" uses its row type`.
    Refuse(Box<pgarbor_common::PgError>),
    /// ALTER TYPE ADD/DROP ATTRIBUTE: reshape the values of composite `type_oid` stored (at any depth)
    /// in column `attnum` of `table`. The flags are "is dropped" per attribute, before and after.
    /// Once an attribute is dropped, stored values carry every attribute position.
    ConformComposite { table: Oid, attnum: i16, type_oid: Oid, old_dropped: Vec<bool>, new_dropped: Vec<bool> },
    /// A table that stores no row of an altered composite type has an index whose key expressions make
    /// them: write its indexes again, without checking them.
    RebuildIndexes { table: Oid },
    /// Partitioning (amendment pgarbor-catalog-09): every row of `table` (and of its partitions,
    /// when partitioned) must satisfy `table`'s partition constraint as the catalog now describes it.
    /// Violation -> 23514 `updated partition constraint for default partition "t" would be
    /// violated by some row` (`default_update`) or `partition constraint of relation "t" is
    /// violated by some row` (ATTACH PARTITION). ATTACH PARTITION (`attaching`) names the partition the
    /// row is stored in, CREATE TABLE ... PARTITION OF names `table`.
    ValidatePartitionRows { table: Oid, default_update: bool, attaching: bool },
}

/// A name change that invalidates the CANONICAL TEXT of stored expressions (defaults, CHECK bodies,
/// index expressions/predicates, view queries, generation expressions, function bodies of
/// BEGIN ATOMIC functions). PostgreSQL stores parsed trees and re-deparses on demand, so a rename
/// is free there; PGArbor stores deparsed text (`StoredExpr::sql`) and therefore asks the SQL layer
/// to re-deparse every affected expression. Passed to the rename operations as an [`ExprRewriter`].
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NameChange {
    /// `ALTER TABLE t RENAME COLUMN old TO new` (also view columns): expressions whose
    /// `depends_on` contains `ObjectAddress::column(table, attnum)`.
    Column { table: Oid, attnum: i16, old: String, new: String },
    /// Rename of a table/view/sequence/index/matview (`nextval('old'::regclass)` defaults,
    /// view queries mentioning the table, ...): expressions depending on `ObjectAddress::relation(oid)`.
    Relation { oid: Oid, old: String, new: String },
    /// `ALTER ... SET SCHEMA` of a relation: qualification of regclass literals / view queries.
    RelationSchema { oid: Oid, old_schema: Oid, new_schema: Oid },
    /// Schema rename: expressions that print the schema qualifier (`s.f(x)`, `'s.seq'::regclass`).
    Schema { oid: Oid, old: String, new: String },
    /// Type rename / SET SCHEMA (`'a'::mood`). `old_schema.old` became `new_schema.new`.
    Type { oid: Oid, old_schema: String, old: String, new_schema: String, new: String },
    /// Rename / SET SCHEMA of an object written as a `'name'::<regtype>` constant (text search
    /// configurations and dictionaries).
    RegObject { regtype: &'static str, old_schema: String, old: String, new_schema: String, new: String },
    /// Function rename / SET SCHEMA. `old_schema.old` became `new_schema.new`.
    Function { oid: Oid, old_schema: String, old: String, new_schema: String, new: String },
}

/// Supplied by the SQL layer (pgarbor-sql owns the deparser). Given a stored expression that
/// depends on the changed object and the change, returns the expression with the SAME meaning and
/// canonical text under the new names (`CHECK ((bb <> ''::text))` after renaming `b` to `bb`;
/// view query ` SELECT a,\n    bb AS b\n   FROM t;`). It may update `bound` and `depends_on`. The
/// catalog calls it once per affected expression, with the catalog snapshot AFTER the rename
/// available through `env` if the rewriter wants to re-bind.
// CONTRACT
pub trait ExprRewriter {
    fn rewrite(
        &self,
        expr: &StoredExpr,
        change: &NameChange,
        env: &crate::env::CatalogEnv,
    ) -> pgarbor_common::Result<StoredExpr>;

    /// The view query (`owner` is the view) or policy condition (`owner` is its table) `expr` after a relation
    /// or column was renamed or moved. `old` is the catalog before the change, in which the text still
    /// binds; the result names the same objects as `new` does.
    fn rewrite_query(
        &self,
        owner: Oid,
        expr: &StoredExpr,
        old: &crate::env::CatalogEnv,
        new: &crate::env::CatalogEnv,
    ) -> pgarbor_common::Result<StoredExpr>;

    /// [`ExprRewriter::rewrite_query`] for the SQL-standard body of `function`.
    fn rewrite_routine_body(
        &self,
        function: &Function,
        body: &StoredExpr,
        old: &crate::env::CatalogEnv,
        new: &crate::env::CatalogEnv,
    ) -> pgarbor_common::Result<StoredExpr>;

    /// [`ExprRewriter::rewrite`] for a trigger's WHEN condition, whose columns are written `old.x` and
    /// `new.x`.
    fn rewrite_trigger_condition(
        &self,
        expr: &StoredExpr,
        change: &NameChange,
        env: &crate::env::CatalogEnv,
    ) -> pgarbor_common::Result<StoredExpr>;

    /// [`ExprRewriter::rewrite_query`] for the condition and actions of a rule of relation `table`.
    fn rewrite_rule(
        &self,
        table: Oid,
        rule: &crate::model::Rule,
        old: &crate::env::CatalogEnv,
        new: &crate::env::CatalogEnv,
    ) -> pgarbor_common::Result<crate::model::Rule>;
}

/// Returns every expression unchanged (tests, and statements that provably affect no expression).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoRewrite;

impl ExprRewriter for NoRewrite {
    fn rewrite(
        &self,
        expr: &StoredExpr,
        _change: &NameChange,
        _env: &crate::env::CatalogEnv,
    ) -> pgarbor_common::Result<StoredExpr> {
        Ok(expr.clone())
    }

    fn rewrite_query(
        &self,
        _owner: Oid,
        expr: &StoredExpr,
        _old: &crate::env::CatalogEnv,
        _new: &crate::env::CatalogEnv,
    ) -> pgarbor_common::Result<StoredExpr> {
        Ok(expr.clone())
    }

    fn rewrite_routine_body(
        &self,
        _function: &Function,
        body: &StoredExpr,
        _old: &crate::env::CatalogEnv,
        _new: &crate::env::CatalogEnv,
    ) -> pgarbor_common::Result<StoredExpr> {
        Ok(body.clone())
    }

    fn rewrite_trigger_condition(
        &self,
        expr: &StoredExpr,
        _change: &NameChange,
        _env: &crate::env::CatalogEnv,
    ) -> pgarbor_common::Result<StoredExpr> {
        Ok(expr.clone())
    }

    fn rewrite_rule(
        &self,
        _table: Oid,
        rule: &crate::model::Rule,
        _old: &crate::env::CatalogEnv,
        _new: &crate::env::CatalogEnv,
    ) -> pgarbor_common::Result<crate::model::Rule> {
        Ok(rule.clone())
    }
}

/// `ALTER DEFAULT PRIVILEGES`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefaultPrivilegesSpec {
    /// `FOR ROLE` roles; empty means the current user.
    pub roles: Vec<Oid>,
    /// `IN SCHEMA` schemas; empty means the global entry.
    pub schemas: Vec<Oid>,
    pub kind: crate::acl::AclObject,
    pub is_grant: bool,
    /// `WITH GRANT OPTION` for GRANT, `GRANT OPTION FOR` for REVOKE.
    pub grant_option: bool,
    /// `None` is `ALL [PRIVILEGES]`.
    pub privileges: Option<u32>,
    /// 0 is PUBLIC.
    pub grantees: Vec<Oid>,
    pub cascade: bool,
}

/// An index column named by `ALTER INDEX ... ALTER COLUMN`: its 1-based number or its name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexColumnSpec {
    Number(i16),
    Name(String),
}
