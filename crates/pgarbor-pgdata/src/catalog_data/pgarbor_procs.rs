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

/// Built-in hybrid search functions: BM25, Reciprocal Rank Fusion, and SQ8 scalar quantization.
const BM25_2: BuiltinProc = BuiltinProc {
    oid: 9917,
    name: "pgarbor_bm25",
    prosrc: "pgarbor_bm25",
    ret: 701,
    volatility: Volatility::Immutable,
    nargs: 2,
    arg_types: &[25, 25],
    arg_names: &["query", "doc"],
    ..CURRENT_BRANCH
};
const BM25_7: BuiltinProc = BuiltinProc {
    oid: 9918,
    nargs: 7,
    arg_types: &[25, 25, 701, 20, 20, 701, 701],
    arg_names: &["query", "doc", "avgdl", "doc_count", "doc_freq", "k1", "b"],
    ..BM25_2
};
const RRF_PAIR: BuiltinProc = BuiltinProc {
    oid: 9919,
    name: "pgarbor_rrf",
    prosrc: "pgarbor_rrf",
    ret: 701,
    volatility: Volatility::Immutable,
    strict: false,
    nargs: 3,
    arg_types: &[23, 23, 23],
    arg_names: &["rank_a", "rank_b", "k"],
    ..CURRENT_BRANCH
};
const RRF_ARRAY: BuiltinProc = BuiltinProc {
    oid: 9920,
    nargs: 2,
    arg_types: &[1007, 23],
    arg_names: &["ranks", "k"],
    ..RRF_PAIR
};
const SQ8_QUANTIZE: BuiltinProc = BuiltinProc {
    oid: 9921,
    name: "pgarbor_sq8_quantize",
    prosrc: "pgarbor_sq8_quantize",
    ret: 17,
    volatility: Volatility::Immutable,
    nargs: 1,
    arg_types: &[1021],
    arg_names: &["v"],
    ..CURRENT_BRANCH
};
const SQ8_L2: BuiltinProc = BuiltinProc {
    oid: 9922,
    name: "pgarbor_sq8_l2",
    prosrc: "pgarbor_sq8_l2",
    ret: 701,
    volatility: Volatility::Immutable,
    nargs: 2,
    arg_types: &[17, 17],
    arg_names: &["a", "b"],
    ..CURRENT_BRANCH
};
const SQ8_COSINE: BuiltinProc = BuiltinProc {
    oid: 9923,
    name: "pgarbor_sq8_cosine",
    prosrc: "pgarbor_sq8_cosine",
    ..SQ8_L2
};

/// Zero-ETL file query functions: CSV/TSV reader, JSONL reader, and file/Parquet schema inspector.
const READ_CSV: BuiltinProc = BuiltinProc {
    oid: 9924,
    name: "pgarbor_read_csv",
    prosrc: "pgarbor_read_csv",
    ret: 3802,
    retset: true,
    volatility: Volatility::Volatile,
    nargs: 1,
    arg_types: &[25],
    arg_names: &["path"],
    ..CURRENT_BRANCH
};
const READ_JSONL: BuiltinProc = BuiltinProc {
    oid: 9925,
    name: "pgarbor_read_jsonl",
    prosrc: "pgarbor_read_jsonl",
    ..READ_CSV
};
const FILE_SCHEMA: BuiltinProc = BuiltinProc {
    oid: 9926,
    name: "pgarbor_file_schema",
    prosrc: "pgarbor_file_schema",
    retset: false,
    ..READ_CSV
};

pub const PGARBOR_PROCS: &[BuiltinProc] = &[
    TABLE_AT, TABLE_AT_SHAPED,
    CURRENT_BRANCH, BRANCHES, CREATE, CREATE_FROM, CREATE_AT, RENAME, DELETE, RESET, RESET_FROM, RESET_TO, SNAPSHOT,
    CREATE_BRANCH_AT, CREATE_BRANCH_AT_FROM, REWIND_BRANCH, REWIND_BRANCH_NAMED,
    BM25_2, BM25_7, RRF_PAIR, RRF_ARRAY, SQ8_QUANTIZE, SQ8_L2, SQ8_COSINE,
    READ_CSV, READ_JSONL, FILE_SCHEMA,
];
