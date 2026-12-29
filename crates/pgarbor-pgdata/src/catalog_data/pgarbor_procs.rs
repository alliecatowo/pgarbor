//! PGArbor's own functions (hand-written; PostgreSQL has none of these). They resolve and execute like
//! builtins (`builtin_proc`, `procs_named`) but are deliberately absent from [`super::PROCS`], so
//! `pg_proc` and `information_schema` stay identical to PostgreSQL's. OIDs come from 9900..9999,
//! which PostgreSQL 18 leaves unassigned; they are stored in view definitions and must not change.
use super::{BuiltinProc, ImplModule, ProcKind, Volatility};

/// `pgarbor_current_branch()`.
const CURRENT_BRANCH: BuiltinProc = BuiltinProc {
    oid: 9900,
    name: "pgarbor_current_branch",
    namespace: 11,
    kind: ProcKind::Function,
    ret: 25,
    retset: false,
    volatility: Volatility::Stable,
    strict: true,
    nargs: 0,
    ndefaults: 0,
    arg_types: &[],
    variadic: 0,
    prosrc: "pgarbor_current_branch",
    lang: 12,
    all_arg_types: &[],
    arg_modes: &[],
    arg_names: &[],
    arg_defaults: "",
    module: ImplModule::External,
};

/// `pgarbor_branches()`.
const BRANCHES: BuiltinProc = BuiltinProc {
    oid: 9901,
    name: "pgarbor_branches",
    ret: 2249,
    retset: true,
    prosrc: "pgarbor_branches",
    all_arg_types: &[25, 25, 1184, 20, 20, 16],
    arg_modes: &[b'o', b'o', b'o', b'o', b'o', b'o'],
    arg_names: &["name", "parent", "created", "fork_point", "size_bytes", "is_default"],
    ..CURRENT_BRANCH
};

/// Branch administration (`BranchOp`); each returns the name of the branch or snapshot.
const CREATE: BuiltinProc = BuiltinProc {
    oid: 9902,
    name: "pgarbor_create_branch",
    prosrc: "pgarbor_create_branch",
    volatility: Volatility::Volatile,
    nargs: 1,
    arg_types: &[25],
    arg_names: &["name"],
    ..CURRENT_BRANCH
};
const CREATE_FROM: BuiltinProc = BuiltinProc {
    oid: 9903,
    name: "pgarbor_create_branch",
    prosrc: "pgarbor_create_branch",
    volatility: Volatility::Volatile,
    nargs: 2,
    arg_types: &[25, 25],
    arg_names: &["name", "from_branch"],
    ..CURRENT_BRANCH
};
const CREATE_AT: BuiltinProc = BuiltinProc {
    oid: 9904,
    name: "pgarbor_create_branch",
    prosrc: "pgarbor_create_branch",
    volatility: Volatility::Volatile,
    nargs: 3,
    arg_types: &[25, 25, 25],
    arg_names: &["name", "from_branch", "snapshot"],
    ..CURRENT_BRANCH
};
const RENAME: BuiltinProc = BuiltinProc {
    oid: 9905,
    name: "pgarbor_rename_branch",
    prosrc: "pgarbor_rename_branch",
    volatility: Volatility::Volatile,
    nargs: 2,
    arg_types: &[25, 25],
    arg_names: &["name", "new_name"],
    ..CURRENT_BRANCH
};
const DELETE: BuiltinProc = BuiltinProc {
    oid: 9906,
    name: "pgarbor_delete_branch",
    prosrc: "pgarbor_delete_branch",
    volatility: Volatility::Volatile,
    nargs: 1,
    arg_types: &[25],
    arg_names: &["name"],
    ..CURRENT_BRANCH
};
const RESET: BuiltinProc = BuiltinProc {
    oid: 9907,
    name: "pgarbor_reset_branch",
    prosrc: "pgarbor_reset_branch",
    volatility: Volatility::Volatile,
    nargs: 1,
    arg_types: &[25],
    arg_names: &["name"],
    ..CURRENT_BRANCH
};
const RESET_FROM: BuiltinProc = BuiltinProc {
    oid: 9908,
    name: "pgarbor_reset_branch",
    prosrc: "pgarbor_reset_branch",
    volatility: Volatility::Volatile,
    nargs: 2,
    arg_types: &[25, 25],
    arg_names: &["name", "from_branch"],
    ..CURRENT_BRANCH
};
const RESET_TO: BuiltinProc = BuiltinProc {
    oid: 9909,
    name: "pgarbor_reset_branch_to_snapshot",
    prosrc: "pgarbor_reset_branch_to_snapshot",
    volatility: Volatility::Volatile,
    nargs: 2,
    arg_types: &[25, 25],
    arg_names: &["name", "snapshot"],
    ..CURRENT_BRANCH
};
const SNAPSHOT: BuiltinProc = BuiltinProc {
    oid: 9910,
    name: "pgarbor_create_snapshot",
    prosrc: "pgarbor_create_snapshot",
    volatility: Volatility::Volatile,
    nargs: 2,
    arg_types: &[25, 25],
    arg_names: &["branch", "snapshot"],
    ..CURRENT_BRANCH
};

/// PGArbor's functions in OID order.
/// `pgarbor_table_at(branch, table)`: the rows of one table as another branch has them. The binder
/// infers the columns and calls [`TABLE_AT_SHAPED`].
const TABLE_AT: BuiltinProc = BuiltinProc {
    oid: TABLE_AT_OID,
    name: "pgarbor_table_at",
    ret: 2249,
    retset: true,
    prosrc: "pgarbor_table_at",
    volatility: Volatility::Volatile,
    nargs: 2,
    arg_types: &[25, 25],
    arg_names: &["branch", "table_name"],
    ..CURRENT_BRANCH
};
/// The same with the column list the caller was planned against, checked at execution.
const TABLE_AT_SHAPED: BuiltinProc = BuiltinProc {
    oid: TABLE_AT_SHAPED_OID,
    nargs: 3,
    arg_types: &[25, 25, 25],
    arg_names: &["branch", "table_name", "columns"],
    ..TABLE_AT
};
pub const TABLE_AT_OID: u32 = 9911;
pub const TABLE_AT_SHAPED_OID: u32 = 9912;

/// `pgarbor_create_branch_at(name, target)` and `pgarbor_create_branch_at(name, from_branch, target)`.
const CREATE_BRANCH_AT: BuiltinProc = BuiltinProc {
    oid: 9913,
    name: "pgarbor_create_branch_at",
    prosrc: "pgarbor_create_branch_at",
    volatility: Volatility::Volatile,
    nargs: 2,
    arg_types: &[25, 25],
    arg_names: &["name", "target"],
    ..CURRENT_BRANCH
};
const CREATE_BRANCH_AT_FROM: BuiltinProc = BuiltinProc {
    oid: 9914,
    name: "pgarbor_create_branch_at",
    prosrc: "pgarbor_create_branch_at",
    volatility: Volatility::Volatile,
    nargs: 3,
    arg_types: &[25, 25, 25],
    arg_names: &["name", "from_branch", "target"],
    ..CURRENT_BRANCH
};

/// `pgarbor_rewind_branch(name, target)` and `pgarbor_rewind_branch(name, target, undo_name)`.
const REWIND_BRANCH: BuiltinProc = BuiltinProc {
    oid: 9915,
    name: "pgarbor_rewind_branch",
    prosrc: "pgarbor_rewind_branch",
    volatility: Volatility::Volatile,
    nargs: 2,
    arg_types: &[25, 25],
    arg_names: &["name", "target"],
    ..CURRENT_BRANCH
};
const REWIND_BRANCH_NAMED: BuiltinProc = BuiltinProc {
    oid: 9916,
    name: "pgarbor_rewind_branch",
    prosrc: "pgarbor_rewind_branch",
    volatility: Volatility::Volatile,
    nargs: 3,
    arg_types: &[25, 25, 25],
    arg_names: &["name", "target", "undo_name"],
    ..CURRENT_BRANCH
};

pub const PGARBOR_PROCS: &[BuiltinProc] = &[
    TABLE_AT, TABLE_AT_SHAPED,
    CURRENT_BRANCH, BRANCHES, CREATE, CREATE_FROM, CREATE_AT, RENAME, DELETE, RESET, RESET_FROM, RESET_TO, SNAPSHOT,
    CREATE_BRANCH_AT, CREATE_BRANCH_AT_FROM, REWIND_BRANCH, REWIND_BRANCH_NAMED,
];
