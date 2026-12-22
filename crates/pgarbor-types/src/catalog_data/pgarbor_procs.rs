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

/// PGArbor's functions in OID order.
pub const PGARBOR_PROCS: &[BuiltinProc] = &[CURRENT_BRANCH, BRANCHES];
