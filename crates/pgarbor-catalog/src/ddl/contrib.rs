//! The bundled extensions: their control data and the installer that runs an extension's object
//! list through the ordinary DDL paths, recording what it made as members. PostgreSQL ships these
//! as `contrib` modules (`*.control` plus SQL scripts); PGArbor's C functions are built in
//! (`pgarbor_types::contrib`). Lease CAT-EXT-05.
use super::ext_spec::{AggArgSpec, AggArgsSpec, DefItem, DefVal, FuncRef, QName};
use super::contrib_scripts as scripts;
use super::ext_spec::{OpClassItemSpec, OpFamilyDropSpec, OperRef};
use super::function::FunctionChanges;
use crate::acl::RoleGraph;
use crate::env::CatalogEnv;
use crate::search_path::{SearchPath, SearchPathItem};
use crate::snapshot::CatalogSnapshot;
use super::typedef::non_canonical_array_name;
use crate::builtin;
use crate::model::*;
use crate::naming;
use crate::txn::CatalogTxn;
use super::spec::{ColumnSpec, CreateCompositeSpec};
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::array::Array;
use pgarbor_types::names::TypeName;
use pgarbor_types::{oids, Datum, TypeId};

const LEASE: &str = "CAT-EXT-05";

#[derive(PartialEq)]
pub(crate) struct TypeSpec {
    pub name: &'static str,
    /// Input, output, receive and send function names.
    pub io: [&'static str; 4],
    /// `pg_type.typlen`.
    pub len: i16,
    pub align: u8,
    pub category: u8,
    pub storage: u8,
    pub collatable: bool,
}

#[derive(PartialEq)]
pub(crate) struct FunctionSpec {
    name: &'static str,
    /// (type name, parameter name, `pg_proc.proargmodes` letter).
    args: &'static [(&'static str, &'static str, u8)],
    /// SQL default expressions aligned to the trailing IN/INOUT/VARIADIC parameters.
    defaults: &'static [&'static str],
    ret: &'static str,
    retset: bool,
    symbol: &'static str,
    internal: bool,
    volatility: u8,
    strict: bool,
    parallel: u8,
}

#[allow(clippy::too_many_arguments)]
pub(crate) const fn f(
    name: &'static str,
    args: &'static [(&'static str, &'static str, u8)],
    ret: &'static str,
    retset: bool,
    symbol: &'static str,
    internal: bool,
    volatility: u8,
    strict: bool,
    parallel: u8,
) -> FunctionSpec {
    FunctionSpec { name, args, defaults: &[], ret, retset, symbol, internal, volatility, strict, parallel }
}

#[allow(clippy::too_many_arguments)]
pub(crate) const fn f_defaults(
    name: &'static str,
    args: &'static [(&'static str, &'static str, u8)],
    defaults: &'static [&'static str],
    ret: &'static str,
    retset: bool,
    symbol: &'static str,
    internal: bool,
    volatility: u8,
    strict: bool,
    parallel: u8,
) -> FunctionSpec {
    FunctionSpec { name, args, defaults, ret, retset, symbol, internal, volatility, strict, parallel }
}

#[derive(PartialEq)]
pub(crate) struct AggSpec {
    pub name: &'static str,
    pub ty: &'static str,
    pub transfn: &'static str,
    pub sortop: &'static str,
}

#[derive(PartialEq)]
pub(crate) struct OperatorSpec {
    name: &'static str,
    left: &'static str,
    right: &'static str,
    function: &'static str,
    commutator: &'static str,
    negator: &'static str,
    restrict: &'static str,
    join: &'static str,
    hashes: bool,
    merges: bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) const fn op(
    name: &'static str,
    left: &'static str,
    right: &'static str,
    function: &'static str,
    commutator: &'static str,
    negator: &'static str,
    restrict: &'static str,
    join: &'static str,
    hashes: bool,
    merges: bool,
) -> OperatorSpec {
    OperatorSpec { name, left, right, function, commutator, negator, restrict, join, hashes, merges }
}

#[derive(PartialEq)]
pub(crate) struct CastSpec {
    source: &'static str,
    target: &'static str,
    /// Empty for a binary-coercible cast.
    function: &'static str,
    context: u8,
}

pub(crate) const fn cast(source: &'static str, target: &'static str, function: &'static str, context: u8, _method: u8) -> CastSpec {
    CastSpec { source, target, function, context }
}

/// Strategy number, name, operand types and sort family of an operator of a family.
type ClassOperator = (i32, &'static str, &'static str, &'static str, &'static str);
/// Support number, operand types, name and argument types of a function of a family.
type ClassFunction = (i32, &'static str, &'static str, &'static str, &'static [&'static str]);

/// An operator class and the members of its operator family, which has the same name.
#[derive(PartialEq)]
pub(crate) struct OpClassSpec {
    pub name: &'static str,
    pub method: &'static str,
    pub ty: &'static str,
    pub default: bool,
    /// `STORAGE` type, or empty.
    pub storage: &'static str,
    /// (strategy, operator, left type, right type, sort family of an ordering operator).
    pub operators: &'static [ClassOperator],
    /// (support number, left type, right type, function, its argument types).
    pub functions: &'static [ClassFunction],
}

/// Objects that the same versions of an extension have.
pub(crate) struct Script {
    /// First and last index into [`Control::versions`].
    pub versions: (usize, usize),
    pub types: &'static [TypeSpec],
    pub functions: &'static [FunctionSpec],
    pub aggregates: &'static [AggSpec],
    pub operators: &'static [OperatorSpec],
    pub casts: &'static [CastSpec],
    pub opclasses: &'static [OpClassSpec],
}

/// An extension's control file.
pub(crate) struct Control {
    pub name: &'static str,
    /// Every version `CREATE EXTENSION` can install, oldest first. The last is the default.
    pub versions: &'static [&'static str],
    /// First version whose functions are marked as `scripts` says. Before it all are PARALLEL UNSAFE.
    pub parallel_from: usize,
    pub comment: &'static str,
    pub trusted: bool,
    pub relocatable: bool,
    /// The schema the extension must live in.
    pub schema: Option<&'static str>,
    pub requires: &'static [&'static str],
    pub scripts: &'static [Script],
    /// Statements run through the SQL layer after the objects of `scripts` exist: functions with SQL
    /// bodies and what is built on them.
    pub sql: &'static [&'static str],
    /// Row types made before the functions of `scripts`: name, then (column, type).
    pub composites: &'static [(&'static str, &'static [(&'static str, &'static str)])],
}

impl Control {
    pub fn default_version(&self) -> &'static str {
        self.versions.last().copied().unwrap_or_default()
    }

    /// What the scripts make for `version`.
    fn contents(&self, version: usize) -> Contents {
        let scripts = || self.scripts.iter().filter(move |s| (s.versions.0..=s.versions.1).contains(&version));
        Contents {
            types: scripts().flat_map(|s| s.types).collect(),
            functions: scripts().flat_map(|s| s.functions).collect(),
            aggregates: scripts().flat_map(|s| s.aggregates).collect(),
            operators: scripts().flat_map(|s| s.operators).collect(),
            casts: scripts().flat_map(|s| s.casts).collect(),
            opclasses: scripts().flat_map(|s| s.opclasses).collect(),
            parallel: version >= self.parallel_from,
        }
    }

    /// `requires` as the `name[]` the catalog views show.
    pub fn requires_datum(&self) -> Datum {
        if self.requires.is_empty() {
            return Datum::Null;
        }
        let names = self.requires.iter().map(|n| Datum::text(*n)).collect();
        Datum::Array(Box::new(Array::from_vec(oids::NAME, names)))
    }
}

const NOTHING: Control = Control {
    name: "",
    versions: &[],
    parallel_from: 0,
    comment: "",
    trusted: true,
    relocatable: true,
    schema: None,
    requires: &[],
    scripts: &[],
    sql: &[],
    composites: &[],
};

pub(crate) static CONTROLS: &[Control] = &[
    Control {
        name: "amcheck",
        versions: &["1.5"],
        comment: "functions for verifying relation integrity",
        trusted: false,
        requires: &["plpgsql"],
        scripts: scripts::amcheck::SCRIPTS,
        sql: scripts::amcheck::SQL,
        ..NOTHING
    },
    Control {
        name: "btree_gin",
        versions: &["1.0", "1.1", "1.2", "1.3"],
        comment: "support for indexing common datatypes in GIN",
        scripts: scripts::btree_gin::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "btree_gist",
        versions: &["1.2", "1.3", "1.4", "1.5", "1.6", "1.7", "1.8"],
        parallel_from: 4,
        comment: "support for indexing common datatypes in GiST",
        scripts: scripts::btree_gist::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "citext",
        versions: &["1.4", "1.5", "1.6", "1.7", "1.8"],
        comment: "data type for case-insensitive character strings",
        scripts: scripts::citext::SCRIPTS,
        sql: super::contrib_sql::CITEXT,
        ..NOTHING
    },
    Control {
        name: "cube",
        versions: &["1.2", "1.3", "1.4", "1.5"],
        comment: "data type for multidimensional cubes",
        scripts: scripts::cube::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "dict_int",
        versions: &["1.0"],
        comment: "text search dictionary template for integers",
        scripts: scripts::dict_int::SCRIPTS,
        sql: super::contrib_sql::DICT_INT,
        ..NOTHING
    },
    Control {
        name: "dict_xsyn",
        versions: &["1.0"],
        comment: "text search dictionary template for extended synonym processing",
        scripts: scripts::dict_xsyn::SCRIPTS,
        trusted: false,
        sql: super::contrib_sql::DICT_XSYN,
        ..NOTHING
    },
    Control {
        name: "dblink",
        versions: &["1.2"],
        comment: "connect to other PostgreSQL databases from within a database",
        trusted: false,
        scripts: scripts::dblink::SCRIPTS,
        sql: super::contrib_sql::DBLINK,
        ..NOTHING
    },
    Control {
        name: "earthdistance",
        versions: &["1.1", "1.2"],
        comment: "calculate great-circle distances on the surface of the Earth",
        trusted: false,
        requires: &["cube"],
        scripts: scripts::earthdistance::SCRIPTS,
        sql: super::contrib_sql::EARTHDISTANCE,
        ..NOTHING
    },
    Control {
        name: "file_fdw",
        versions: &["1.0"],
        comment: "foreign-data wrapper for flat file access",
        trusted: false,
        scripts: scripts::file_fdw::SCRIPTS,
        sql: &["CREATE FOREIGN DATA WRAPPER file_fdw HANDLER file_fdw_handler VALIDATOR file_fdw_validator"],
        ..NOTHING
    },
    Control {
        name: "fuzzystrmatch",
        versions: &["1.1", "1.2"],
        comment: "determine similarities and distance between strings",
        scripts: scripts::fuzzystrmatch::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "hstore",
        versions: &["1.4", "1.5", "1.6", "1.7", "1.8"],
        comment: "data type for storing sets of (key, value) pairs",
        scripts: scripts::hstore::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "intarray",
        versions: &["1.2", "1.3", "1.4", "1.5"],
        comment: "functions, operators, and index support for 1-D arrays of integers",
        scripts: scripts::intarray::SCRIPTS,
        sql: super::contrib_sql::INTARRAY,
        ..NOTHING
    },
    Control {
        name: "ltree",
        versions: &["1.1", "1.2", "1.3"],
        comment: "data type for hierarchical tree-like structures",
        scripts: scripts::ltree::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "pg_trgm",
        versions: &["1.3", "1.4", "1.5", "1.6"],
        comment: "text similarity measurement and index searching based on trigrams",
        scripts: scripts::pg_trgm::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "pgcrypto",
        versions: &["1.3", "1.4"],
        comment: "cryptographic functions",
        scripts: scripts::pgcrypto::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "plpgsql",
        versions: &["1.0"],
        comment: "PL/pgSQL procedural language",
        relocatable: false,
        schema: Some("pg_catalog"),
        ..NOTHING
    },
    Control {
        name: "tablefunc",
        versions: &["1.0"],
        comment: "functions that manipulate whole tables, including crosstab",
        scripts: scripts::tablefunc::SCRIPTS,
        composites: &[
            ("tablefunc_crosstab_2", &[("row_name", "text"), ("category_1", "text"), ("category_2", "text")]),
            ("tablefunc_crosstab_3", &[("row_name", "text"), ("category_1", "text"), ("category_2", "text"), ("category_3", "text")]),
            ("tablefunc_crosstab_4", &[("row_name", "text"), ("category_1", "text"), ("category_2", "text"), ("category_3", "text"), ("category_4", "text")]),
        ],
        ..NOTHING
    },
    Control {
        name: "unaccent",
        versions: &["1.1"],
        comment: "text search dictionary that removes accents",
        scripts: scripts::unaccent::SCRIPTS,
        sql: super::contrib_sql::UNACCENT,
        ..NOTHING
    },
    Control {
        name: "autoinc",
        versions: &["1.0"],
        comment: "functions for autoincrementing fields",
        trusted: false,
        scripts: scripts::autoinc::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "insert_username",
        versions: &["1.0"],
        comment: "functions for tracking who changed a table",
        trusted: false,
        scripts: scripts::insert_username::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "lo",
        versions: &["1.2"],
        comment: "Large Object maintenance",
        scripts: scripts::lo::SCRIPTS,
        sql: super::contrib_sql::LO,
        ..NOTHING
    },
    Control {
        name: "moddatetime",
        versions: &["1.0"],
        comment: "functions for tracking last modification time",
        trusted: false,
        scripts: scripts::moddatetime::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "refint",
        versions: &["1.0"],
        comment: "functions for implementing referential integrity (obsolete)",
        trusted: false,
        scripts: scripts::refint::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "tcn",
        versions: &["1.0"],
        comment: "Triggered change notifications",
        scripts: scripts::tcn::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "isn",
        versions: &["1.1", "1.2", "1.3"],
        comment: "data types for international product numbering standards",
        scripts: scripts::isn::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "seg",
        versions: &["1.1", "1.2", "1.3", "1.4"],
        comment: "data type for representing line segments or floating-point intervals",
        scripts: scripts::seg::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "tsm_system_rows",
        versions: &["1.0"],
        comment: "TABLESAMPLE method which accepts number of rows as a limit",
        scripts: scripts::tsm_system_rows::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "tsm_system_time",
        versions: &["1.0"],
        comment: "TABLESAMPLE method which accepts time in milliseconds as a limit",
        scripts: scripts::tsm_system_time::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "pg_stat_statements",
        versions: &["1.12"],
        comment: "track planning and execution statistics of all SQL statements executed",
        trusted: false,
        scripts: scripts::pg_stat_statements::SCRIPTS,
        sql: super::contrib_sql::PG_STAT_STATEMENTS,
        ..NOTHING
    },
    Control {
        name: "bloom",
        versions: &["1.0"],
        comment: "bloom access method - signature file based index",
        trusted: false,
        scripts: scripts::bloom::SCRIPTS,
        sql: scripts::bloom::SQL,
        ..NOTHING
    },
    Control {
        name: "intagg",
        versions: &["1.1"],
        comment: "integer aggregator and enumerator (obsolete)",
        trusted: false,
        scripts: scripts::intagg::SCRIPTS,
        sql: scripts::intagg::SQL,
        ..NOTHING
    },
    Control {
        name: "postgres_fdw",
        versions: &["1.0", "1.1", "1.2"],
        comment: "foreign-data wrapper for remote PostgreSQL servers",
        trusted: false,
        scripts: scripts::postgres_fdw::SCRIPTS,
        sql: scripts::postgres_fdw::SQL,
        ..NOTHING
    },
    Control {
        name: "uuid-ossp",
        versions: &["1.1"],
        comment: "generate universally unique identifiers (UUIDs)",
        scripts: scripts::uuid_ossp::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "vector",
        versions: &["0.8.0"],
        comment: "vector data type and ivfflat and hnsw access methods",
        scripts: scripts::vector::SCRIPTS,
        sql: scripts::vector::SQL,
        ..NOTHING
    },
    Control {
        name: "pgjwt",
        versions: &["0.2.0"],
        comment: "JSON Web Token API for Postgresql",
        scripts: scripts::pgjwt::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "supabase_vault",
        versions: &["0.3.1"],
        comment: "Supabase Vault Extension",
        relocatable: false,
        scripts: scripts::supabase_vault::SCRIPTS,
        sql: scripts::supabase_vault::SQL,
        ..NOTHING
    },
    Control {
        name: "pg_cron",
        versions: &["1.6"],
        comment: "Job scheduler for PostgreSQL",
        trusted: false,
        relocatable: false,
        scripts: scripts::pg_cron::SCRIPTS,
        sql: scripts::pg_cron::SQL,
        ..NOTHING
    },
    Control {
        name: "pg_net",
        versions: &["0.14.0"],
        comment: "Async HTTP",
        trusted: false,
        relocatable: false,
        scripts: scripts::pg_net::SCRIPTS,
        sql: scripts::pg_net::SQL,
        ..NOTHING
    },
    Control {
        name: "pg_jsonschema",
        versions: &["0.3.3"],
        comment: "JSON Schema validation for json and jsonb",
        scripts: scripts::pg_jsonschema::SCRIPTS,
        ..NOTHING
    },
    Control {
        name: "pageinspect",
        versions: &["1.12"],
        comment: "inspect the contents of database pages at a low level",
        trusted: false,
        scripts: scripts::pageinspect::SCRIPTS,
        sql: scripts::pageinspect::SQL,
        ..NOTHING
    },
    Control {
        name: "pg_buffercache",
        versions: &["1.6"],
        comment: "examine the shared buffer cache",
        trusted: false,
        requires: &["plpgsql"],
        scripts: scripts::pg_buffercache::SCRIPTS,
        sql: scripts::pg_buffercache::SQL,
        ..NOTHING
    },
    Control {
        name: "pg_freespacemap",
        versions: &["1.2", "1.3"],
        comment: "examine the free space map (FSM)",
        trusted: false,
        requires: &["plpgsql"],
        scripts: scripts::pg_freespacemap::SCRIPTS,
        sql: scripts::pg_freespacemap::SQL,
        ..NOTHING
    },
    Control {
        name: "pg_logicalinspect",
        versions: &["1.0"],
        comment: "functions to inspect logical decoding components",
        trusted: false,
        scripts: scripts::pg_logicalinspect::SCRIPTS,
        sql: scripts::pg_logicalinspect::SQL,
        ..NOTHING
    },
    Control {
        name: "pg_prewarm",
        versions: &["1.2"],
        comment: "prewarm relation data",
        trusted: false,
        requires: &["plpgsql"],
        scripts: scripts::pg_prewarm::SCRIPTS,
        sql: scripts::pg_prewarm::SQL,
        ..NOTHING
    },
    Control {
        name: "pg_surgery",
        versions: &["1.0"],
        comment: "extension to perform surgery on a damaged relation",
        trusted: false,
        scripts: scripts::pg_surgery::SCRIPTS,
        sql: scripts::pg_surgery::SQL,
        ..NOTHING
    },
    Control {
        name: "pg_visibility",
        versions: &["1.2"],
        comment: "examine the visibility map (VM) and page-level visibility info",
        trusted: false,
        requires: &["plpgsql"],
        scripts: scripts::pg_visibility::SCRIPTS,
        sql: scripts::pg_visibility::SQL,
        ..NOTHING
    },
    Control {
        name: "pg_walinspect",
        versions: &["1.1"],
        comment: "functions to inspect contents of PostgreSQL Write-Ahead Log",
        trusted: false,
        scripts: scripts::pg_walinspect::SCRIPTS,
        sql: scripts::pg_walinspect::SQL,
        ..NOTHING
    },
    Control {
        name: "pgrowlocks",
        versions: &["1.2"],
        comment: "show row-level locking information",
        trusted: false,
        requires: &["plpgsql"],
        scripts: scripts::pgrowlocks::SCRIPTS,
        sql: scripts::pgrowlocks::SQL,
        ..NOTHING
    },
    Control {
        name: "pgstattuple",
        versions: &["1.5"],
        comment: "show tuple-level statistics",
        trusted: false,
        requires: &["plpgsql"],
        scripts: scripts::pgstattuple::SCRIPTS,
        sql: scripts::pgstattuple::SQL,
        ..NOTHING
    },
    Control {
        name: "sslinfo",
        versions: &["1.2"],
        comment: "information about SSL certificates",
        trusted: false,
        requires: &["plpgsql"],
        scripts: scripts::sslinfo::SCRIPTS,
        sql: scripts::sslinfo::SQL,
        ..NOTHING
    },
    Control {
        name: "xml2",
        versions: &["1.1", "1.2"],
        comment: "XPath querying and XSLT",
        trusted: false,
        relocatable: false,
        scripts: scripts::xml2::SCRIPTS,
        sql: super::contrib_sql::XML2,
        ..NOTHING
    },
];

pub(crate) fn control(name: &str) -> Option<&'static Control> {
    CONTROLS.iter().find(|c| c.name == name)
}

/// `pg_proc.probin` of an extension's C function `symbol`: the module PostgreSQL loads it from.
pub(crate) fn module_of(symbol: &str) -> Option<String> {
    let has = |c: &&Control| c.scripts.iter().flat_map(|s| s.functions).any(|f| !f.internal && f.symbol == symbol);
    let module = match CONTROLS.iter().find(has)?.name {
        "xml2" => "pgxml",
        "intarray" => "_int",
        name => name,
    };
    Some(format!("$libdir/{module}"))
}

/// The objects of one version of an extension, or some of them.
struct Contents {
    types: Vec<&'static TypeSpec>,
    functions: Vec<&'static FunctionSpec>,
    aggregates: Vec<&'static AggSpec>,
    operators: Vec<&'static OperatorSpec>,
    casts: Vec<&'static CastSpec>,
    opclasses: Vec<&'static OpClassSpec>,
    /// The functions are marked as they say.
    parallel: bool,
}

/// What an update changes in an operator family.
struct FamilyChange {
    name: &'static str,
    method: &'static str,
    operators: Vec<&'static ClassOperator>,
    functions: Vec<&'static ClassFunction>,
    /// Operator members that the new version no longer has.
    removed: Vec<&'static ClassOperator>,
}

/// What an update does.
struct Changes {
    add: Contents,
    families: Vec<FamilyChange>,
    /// Operators and functions that the new version drops.
    dropped: Vec<&'static OperatorSpec>,
    dropped_fns: Vec<&'static FunctionSpec>,
}

/// What `new` has that `old` has not. `None` if something of `old` is gone.
fn added<T: PartialEq>(old: &[&'static T], new: &[&'static T]) -> Option<Vec<&'static T>> {
    if !old.iter().all(|o| new.contains(o)) {
        return None;
    }
    Some(new.iter().copied().filter(|n| !old.contains(n)).collect())
}

impl Contents {
    /// What an update from here to `new` creates, and what it adds to families that exist. `None` if it
    /// also changes or drops something else.
    fn changes(&self, new: &Contents) -> Option<Changes> {
        let mut families = Vec::new();
        for old in &self.opclasses {
            let new = new.opclasses.iter().find(|n| n.name == old.name && n.method == old.method)?;
            if (new.ty, new.default, new.storage) != (old.ty, old.default, old.storage) {
                return None;
            }
            let operators: Vec<_> = new.operators.iter().filter(|o| !old.operators.contains(o)).collect();
            let removed: Vec<_> = old.operators.iter().filter(|o| !new.operators.contains(o)).collect();
            let functions = added(&old.functions.iter().collect::<Vec<_>>(), &new.functions.iter().collect::<Vec<_>>())?;
            if !operators.is_empty() || !functions.is_empty() || !removed.is_empty() {
                families.push(FamilyChange { name: old.name, method: old.method, operators, functions, removed });
            }
        }
        let is_new = |n: &&'static OpClassSpec| !self.opclasses.iter().any(|o| o.name == n.name && o.method == n.method);
        let contents = Contents {
            types: added(&self.types, &new.types)?,
            functions: new.functions.iter().copied().filter(|f| !self.functions.contains(f)).collect(),
            aggregates: added(&self.aggregates, &new.aggregates)?,
            operators: new.operators.iter().copied().filter(|o| !self.operators.contains(o)).collect(),
            casts: added(&self.casts, &new.casts)?,
            opclasses: new.opclasses.iter().copied().filter(is_new).collect(),
            parallel: new.parallel,
        };
        let dropped = self.operators.iter().copied().filter(|o| !new.operators.contains(o)).collect();
        let dropped_fns = self.functions.iter().copied().filter(|f| !new.functions.contains(f)).collect();
        Some(Changes { add: contents, families, dropped, dropped_fns })
    }
}

/// A `CREATE EXTENSION` that passed the checks made before anything is created. The caller installs
/// [`missing`](Self::missing) first, then calls `CatalogTxn::install_extension` and runs the statements
/// it returns, all as [`script_role`](Self::script_role) with [`script_path`](Self::script_path). Or an
/// `ALTER EXTENSION ... UPDATE`, which `CatalogTxn::update_extension` carries out the same way.
#[derive(Clone)]
pub struct ExtensionPlan {
    control: &'static Control,
    version: usize,
    /// The version an update starts from.
    from: Option<usize>,
    namespace: Oid,
    owner: Oid,
    /// Required extensions that `CASCADE` installs, in order.
    pub missing: Vec<&'static str>,
}

impl ExtensionPlan {
    pub fn name(&self) -> &'static str {
        self.control.name
    }

    pub fn is_update(&self) -> bool {
        self.from.is_some()
    }

    /// PG `execute_extension_script`: a trusted extension's script runs as the bootstrap superuser
    /// when the installing role is not a superuser itself but may create in the database.
    pub fn script_role(&self, env: &CatalogEnv) -> Result<Oid> {
        let graph = RoleGraph::build(env.snapshot(), env.database())?;
        if graph.is_superuser(self.owner) {
            return Ok(self.owner);
        }
        let action = if self.is_update() { "update" } else { "create" };
        let denied = |need: &str| {
            PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied to {action} extension \"{}\"", self.control.name))
                .with_hint(format!("Must {need} to {action} this extension."))
        };
        if !self.control.trusted {
            return Err(denied("be superuser"));
        }
        super::schema::check_database_create(env.snapshot(), &graph, env.database(), self.owner)
            .map_err(|_| denied("have CREATE privilege on current database"))?;
        Ok(builtin::BOOTSTRAP_SUPERUSER)
    }

    /// The search path of the script: the extension's schema, then those of the extensions it requires.
    pub fn script_path(&self, env: &CatalogEnv) -> SearchPath {
        let required = self.control.requires.iter().filter_map(|dep| {
            let oid = env.extension_oid(dep)?;
            env.snapshot().user_extension(oid).map(|e| e.namespace)
        });
        let required = required.filter(|&namespace| namespace != builtin::PG_CATALOG_NAMESPACE);
        let mut items: Vec<SearchPathItem> = Vec::new();
        // The target comes first even when it is pg_catalog: it is where the script creates.
        for namespace in std::iter::once(self.namespace).chain(required) {
            let Some(schema) = env.snapshot().namespace(namespace) else { continue };
            let item = SearchPathItem::Name(schema.name.clone());
            if !items.contains(&item) {
                items.push(item);
            }
        }
        items.push(SearchPathItem::Name("pg_temp".to_string()));
        SearchPath { items }
    }

    /// Replace `@extschema@` placeholders with the extension's quoted target schema name,
    /// matching PostgreSQL's `execute_extension_script`.
    pub fn substitute_extschema(&self, env: &CatalogEnv, sql: &str) -> Result<String> {
        if !sql.contains("@extschema@") {
            return Ok(sql.to_string());
        }
        let name = env
            .snapshot()
            .namespace(self.namespace)
            .map(|n| n.name.as_str())
            .ok_or_else(|| crate::errors::cache_lookup_failed("namespace", self.namespace))?;
        let quoted = pgarbor_types::text::format::quote_identifier(name)?;
        Ok(sql.replace("@extschema@", &quoted))
    }
}

/// The type names and schema of the extension being installed.
struct Installing {
    schema: String,
    namespace: Oid,
    own: Vec<(&'static str, Oid)>,
    /// Name and schema of each type of the extensions this one requires.
    required: Vec<(String, String)>,
    members: Vec<ObjectAddress>,
}

impl Installing {
    fn qname(&self, name: &str) -> QName {
        QName { schema: Some(self.schema.clone()), name: name.to_string() }
    }

    /// A script's type name (`_x` = array of `x`), qualified.
    fn type_name(&self, name: &str) -> TypeName {
        let (element, dims) = match name.strip_prefix('_') {
            Some(e) => (e, 1),
            None => (name, 0),
        };
        let schema = if self.own.iter().any(|(n, _)| *n == element) {
            self.schema.clone()
        } else {
            let required = self.required.iter().find(|(n, _)| n == element);
            required.map_or_else(|| "pg_catalog".to_string(), |(_, schema)| schema.clone())
        };
        TypeName {
            schema: Some(schema),
            name: element.to_string(),
            quoted: true,
            typmods: Vec::new(),
            array_dims: dims,
            interval_range: None,
            deferred_typmod: None,
        }
    }
}

/// The CREATE OPERATOR clauses of `o`.
fn operator_definition(x: &Installing, o: &OperatorSpec, all: &Contents) -> Vec<DefItem> {
    let function = |n: &str| DefVal::Type { tn: x.type_name(o.right), setof: false, qname: Some(x.qname(n)) };
    let estimator = |n: &str| DefVal::Type {
        tn: x.type_name(o.right),
        setof: false,
        qname: Some(if all.functions.iter().any(|f| f.name == n) {
            x.qname(n)
        } else {
            QName { schema: Some("pg_catalog".to_string()), name: n.to_string() }
        }),
    };
    let typed = |n: &str| DefVal::Type { tn: x.type_name(n), setof: false, qname: None };
    let mut defs = vec![def("function", function(o.function)), def("rightarg", typed(o.right))];
    if !o.left.is_empty() {
        defs.push(def("leftarg", typed(o.left)));
    }
    for (key, name) in [("commutator", o.commutator), ("negator", o.negator)] {
        if !name.is_empty() {
            defs.push(def(key, DefVal::Oper(x.qname(name))));
        }
    }
    for (key, name) in [("restrict", o.restrict), ("join", o.join)] {
        if !name.is_empty() {
            defs.push(def(key, estimator(name)));
        }
    }
    for (key, set) in [("hashes", o.hashes), ("merges", o.merges)] {
        if set {
            defs.push(def(key, DefVal::Str("true".to_string())));
        }
    }
    defs
}

/// The members of an operator family. An operator or function of the extension itself is in its schema.
fn family_items(x: &Installing, operators: &[&ClassOperator], functions: &[&ClassFunction], all: &Contents) -> Vec<OpClassItemSpec> {
    let catalog = |name: &str| QName { schema: Some("pg_catalog".to_string()), name: name.to_string() };
    let mut items = Vec::new();
    for (number, name, left, right, family) in operators {
        let own = all.operators.iter().any(|o| o.name == *name && o.left == *left && o.right == *right);
        items.push(OpClassItemSpec::Operator {
            number: *number,
            op: if own { x.qname(name) } else { catalog(name) },
            types: Some((Some(x.type_name(left)), Some(x.type_name(right)))),
            order_family: (!family.is_empty()).then(|| catalog(family)),
        });
    }
    for (number, left, right, name, args) in functions {
        let own = all.functions.iter().any(|f| f.name == *name);
        let args = args.iter().map(|a| x.type_name(a)).collect();
        items.push(OpClassItemSpec::Function {
            number: *number,
            types: Some(vec![Some(x.type_name(left)), Some(x.type_name(right))]),
            func: FuncRef { name: if own { x.qname(name) } else { catalog(name) }, args: Some(args) },
        });
    }
    items
}

fn def(name: &str, value: DefVal) -> DefItem {
    DefItem { name: name.to_string(), value: Some(value), pos: None, arg_pos: None }
}

impl<'a> CatalogTxn<'a> {
    /// The checks of CREATE EXTENSION that come before its script (PG `CreateExtension` and
    /// `CreateExtensionInternal`). `None` when `IF NOT EXISTS` finds the extension.
    pub fn plan_extension(
        &mut self,
        if_not_exists: bool,
        name: &str,
        schema: Option<&str>,
        version: Option<&str>,
        cascade: bool,
    ) -> Result<Option<ExtensionPlan>> {
        let env = self.env()?;
        if env.extension_oid(name).is_some() {
            if if_not_exists {
                let msg = format!("extension \"{name}\" already exists, skipping");
                self.notice(PgError::new(SqlState::DUPLICATE_OBJECT, msg).with_severity(Severity::Notice));
                return Ok(None);
            }
            return Err(PgError::new(SqlState::DUPLICATE_OBJECT, format!("extension \"{name}\" already exists")));
        }
        let Some(control) = control(name) else {
            if super::ext_misc::CONTRIB_EXTENSIONS.contains(&name) {
                return Err(PgError::unimplemented(LEASE, format!("CREATE EXTENSION {name}")));
            }
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("extension \"{name}\" is not available"))
                .with_hint("The extension must first be installed on the system where PostgreSQL is running."));
        };
        let version_index = match version {
            None => control.versions.len() - 1,
            Some(v) => match control.versions.iter().position(|have| *have == v) {
                Some(i) => i,
                None => {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("extension \"{name}\" has no installation script nor update path for version \"{v}\""),
                    ));
                }
            },
        };
        let namespace = match (schema, control.schema) {
            (Some(s), fixed) => {
                let written = env.namespace_oid(s)?;
                match fixed {
                    // CASCADE hands the same SCHEMA to every extension, so there it gives way.
                    Some(fixed) if fixed != s && !cascade => {
                        return Err(PgError::new(
                            SqlState::FEATURE_NOT_SUPPORTED,
                            format!("extension \"{name}\" must be installed in schema \"{fixed}\""),
                        ));
                    }
                    Some(fixed) => env.namespace_oid(fixed)?,
                    None => written,
                }
            }
            (None, Some(fixed)) => env.namespace_oid(fixed)?,
            (None, None) => env.creation_namespace()?,
        };
        // Objects in a temporary schema could be replaced by anyone who later gets that schema (18.7
        // `extension_search_path_element_check`, CVE-2026-6467).
        // The session's temporary schema has a name before it has a row: it is made for the first temporary object.
        let schema = match env.snapshot().namespace(namespace) {
            Some(n) => Some(n.name.clone()),
            None => env.path().temp_namespace.filter(|t| *t == namespace).map(crate::search_path::temp_namespace_name),
        };
        if let Some(n) = schema {
            if n == "$user" || n == "pg_temp" || n.starts_with("pg_temp_") || n.starts_with("pg_toast_temp_") {
                let message = format!("unacceptable extension schema name \"{n}\"");
                return Err(PgError::new(SqlState(*b"42939"), message));
            }
        }
        let mut missing = Vec::new();
        for dep in control.requires {
            if env.extension_oid(dep).is_some() {
                continue;
            }
            if !cascade {
                return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("required extension \"{dep}\" is not installed"))
                    .with_hint("Use CREATE EXTENSION ... CASCADE to install required extensions too."));
            }
            missing.push(*dep);
        }
        Ok(Some(ExtensionPlan { control, version: version_index, from: None, namespace, owner: self.current_user(), missing }))
    }

    /// Create the extension and the objects of its script; returns the statements left to run.
    pub fn install_extension(&mut self, plan: &ExtensionPlan) -> Result<&'static [&'static str]> {
        let control = plan.control;
        if control.name == "plpgsql" {
            self.restore_plpgsql(plan)?;
            return Ok(control.sql);
        }
        let env = self.env()?;
        let mut requires = Vec::new();
        for dep in control.requires {
            let oid = env.extension_oid(dep).ok_or_else(|| {
                PgError::new(SqlState::UNDEFINED_OBJECT, format!("required extension \"{dep}\" is not installed"))
            })?;
            requires.push(oid);
        }
        let members = self.install_objects(control, plan.version, plan.namespace)?;
        let oid = self.new_oid()?;
        self.put_ext(ExtObject::Extension(Extension {
            oid,
            name: control.name.to_string(),
            owner: plan.owner,
            namespace: plan.namespace,
            relocatable: control.relocatable,
            version: control.versions[plan.version].to_string(),
            members,
            auto_dependents: Vec::new(),
            requires,
        }))?;
        self.comment_extension(oid, control.comment)?;
        Ok(control.sql)
    }

    /// PG `CreateExtensionInternal` comments the extension with the `comment` of its control file.
    fn comment_extension(&mut self, oid: Oid, comment: &str) -> Result<()> {
        let key = DescriptionKey { objoid: oid, classoid: ObjClass::Extension.classid(), objsubid: 0 };
        self.set_description(key, Some(comment))
    }

    /// Make the functions and types that exist now but not in `before` members of the planned
    /// extension: its SQL statements created them.
    pub fn adopt_script_objects(&mut self, plan: &ExtensionPlan, before: &CatalogSnapshot) -> Result<()> {
        let snap = self.snapshot()?;
        let namespaces = snap
            .data()
            .namespaces
            .keys()
            .filter(|o| !before.data().namespaces.contains_key(*o))
            .map(|o| ObjectAddress::new(ObjClass::Namespace, *o));
        let relations = snap
            .data()
            .relations
            .keys()
            .filter(|o| !before.data().relations.contains_key(*o))
            .map(|o| ObjectAddress::relation(*o));
        // Standalone sequences, or sequences owned by pre-existing tables, must be adopted so
        // DROP EXTENSION does not orphan them. Sequences owned by newly created tables follow
        // their table's dependency drop.
        let sequences = snap
            .data()
            .sequences
            .iter()
            .filter(|(o, s)| {
                !before.data().sequences.contains_key(*o)
                    && s.owned_by.is_none_or(|(tbl, _)| before.data().relations.contains_key(&tbl))
            })
            .map(|(o, _)| ObjectAddress::relation(*o));
        // Indexes on newly created tables drop with their table; adopt indexes added to
        // pre-existing tables so DROP EXTENSION cleans them up.
        let indexes = snap
            .data()
            .indexes
            .iter()
            .filter(|(o, idx)| {
                !before.data().indexes.contains_key(*o)
                    && before.data().relations.contains_key(&idx.table)
            })
            .map(|(o, _)| ObjectAddress::relation(*o));
        let functions = snap.data().functions.keys().filter(|o| before.function(**o).is_none()).map(|o| ObjectAddress::proc(*o));
        // A type's array type is created with it, so it is a member too (PG `recordDependencyOnCurrentExtension`).
        let types = snap.data().types.iter().filter(|(o, _)| before.type_obj(**o).is_none()).flat_map(|(o, t)| {
            let array = (t.array_type != 0).then_some(t.array_type);
            std::iter::once(*o).chain(array).map(ObjectAddress::type_)
        });
        let dictionaries = snap.data().ext.iter().filter_map(|(o, object)| {
            let class = match object {
                ExtObject::TsDict(_) => ObjClass::TsDictionary,
                ExtObject::TsTemplate(_) => ObjClass::TsTemplate,
                _ => return None,
            };
            (!before.data().ext.contains_key(o)).then(|| ObjectAddress::new(class, *o))
        });
        let wrappers = snap
            .foreign_wrappers()
            .filter(|w| before.foreign_wrapper(w.oid).is_none())
            .map(|w| ObjectAddress::new(ObjClass::ForeignDataWrapper, w.oid));
        let access_methods = snap
            .user_access_methods()
            .into_iter()
            .filter(|a| before.user_access_methods().iter().all(|b| b.oid != a.oid))
            .map(|a| ObjectAddress::new(ObjClass::AccessMethod, a.oid));
        let opclasses = snap
            .user_opclasses()
            .filter(|c| before.user_opclass(c.oid).is_none())
            .map(|c| ObjectAddress::new(ObjClass::OpClass, c.oid));
        let opfamilies = snap
            .user_opfamilies()
            .filter(|f| before.user_opfamily(f.oid).is_none())
            .map(|f| ObjectAddress::new(ObjClass::OpFamily, f.oid));
        let created: Vec<ObjectAddress> = namespaces
            .chain(relations)
            .chain(sequences)
            .chain(indexes)
            .chain(functions)
            .chain(types)
            .chain(dictionaries)
            .chain(wrappers)
            .chain(access_methods)
            .chain(opclasses)
            .chain(opfamilies)
            .collect();
        let mut extension = snap
            .user_extensions()
            .find(|e| e.name == plan.control.name)
            .cloned()
            .ok_or_else(|| PgError::internal("the extension being installed is gone"))?;
        for object in created {
            if !extension.members.contains(&object) {
                extension.members.push(object);
            }
        }
        self.put_ext(ExtObject::Extension(extension))
    }

    /// CREATE EXTENSION plpgsql after it was dropped: its language and handlers are compiled in, so
    /// they come back with the OIDs initdb gave them.
    fn restore_plpgsql(&mut self, plan: &ExtensionPlan) -> Result<()> {
        for oid in builtin::PLPGSQL_HANDLERS {
            self.remove(ObjKind::Ext, oid)?;
        }
        self.remove(ObjKind::Ext, builtin::LANG_PLPGSQL)?;
        let owner = self.current_user();
        if owner != builtin::BOOTSTRAP_SUPERUSER {
            let language = self.snapshot()?.language(builtin::LANG_PLPGSQL);
            let language = language.ok_or_else(|| crate::errors::cache_lookup_failed("language", builtin::LANG_PLPGSQL))?;
            self.put_ext(ExtObject::Language(Language { owner, ..language }))?;
        }
        self.put_ext(ExtObject::Extension(Extension {
            oid: builtin::EXTENSION_PLPGSQL,
            name: plan.control.name.to_string(),
            owner: plan.owner,
            namespace: plan.namespace,
            relocatable: plan.control.relocatable,
            version: plan.control.versions[plan.version].to_string(),
            members: Vec::new(),
            auto_dependents: Vec::new(),
            requires: Vec::new(),
        }))?;
        self.comment_extension(builtin::EXTENSION_PLPGSQL, plan.control.comment)
    }

    /// Run the object lists of `control`'s version in schema `namespace` and return the members.
    fn install_objects(&mut self, control: &Control, version: usize, namespace: Oid) -> Result<Vec<ObjectAddress>> {
        let mut x = self.installing(control, namespace)?;
        let all = control.contents(version);
        for (name, columns) in control.composites {
            self.install_composite(&mut x, name, columns)?;
        }
        self.install_contents(&mut x, &all, &all)?;
        Ok(x.members)
    }

    fn install_composite(&mut self, x: &mut Installing, name: &'static str, columns: &[(&str, &str)]) -> Result<()> {
        let mut attributes = Vec::with_capacity(columns.len());
        for (column, ty) in columns {
            attributes.push(ColumnSpec::new(*column, TypeId::of(self.script_type(x, ty)?)));
        }
        let owner = self.current_user();
        let spec = CreateCompositeSpec { namespace: x.namespace, name: name.to_string(), owner, attributes };
        // It answers with the OID of the relation, not of the type.
        self.create_composite(&spec)?;
        x.own.push((name, 0));
        let env = self.env()?;
        let oid = super::ext_operator::resolve_tn(&env, &x.type_name(name))?;
        let array = pgarbor_types::registry::array_type_of(&env, oid);
        if let Some(own) = x.own.last_mut() {
            own.1 = oid;
        }
        x.members.extend(std::iter::once(oid).chain(array).map(ObjectAddress::type_));
        Ok(())
    }

    fn installing(&mut self, control: &Control, namespace: Oid) -> Result<Installing> {
        let env = self.env()?;
        let schema = env.snapshot().namespace(namespace).ok_or_else(|| crate::errors::cache_lookup_failed("namespace", namespace))?.name.clone();
        let mut x = Installing { schema, namespace, own: Vec::new(), required: Vec::new(), members: Vec::new() };
        // The types of required extensions are named like the script's own.
        for dep in &control.requires.iter().filter_map(|d| env.extension_oid(d)).collect::<Vec<Oid>>() {
            let Some(extension) = env.snapshot().user_extension(*dep) else { continue };
            for member in extension.members.iter().filter(|m| m.class == ObjClass::Type) {
                if let Some(t) = env.snapshot().type_obj(member.oid) {
                    let schema = env.snapshot().namespace(t.namespace).map(|n| n.name.clone()).unwrap_or_default();
                    x.required.push((t.name.clone(), schema));
                }
            }
        }
        Ok(x)
    }

    /// ALTER EXTENSION name UPDATE [TO version] (PG `ExecAlterExtensionStmt`), up to the script. `None`
    /// when that version is installed.
    pub fn plan_extension_update(&mut self, name: &str, version: Option<&str>) -> Result<Option<ExtensionPlan>> {
        let env = self.env()?;
        let Some(oid) = env.extension_oid(name) else {
            return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("extension \"{name}\" does not exist")));
        };
        if self.require_owner(&ObjectAddress::new(ObjClass::Extension, oid)).is_err() {
            return Err(crate::errors::must_be_owner("extension", name));
        }
        let snap = env.snapshot();
        let stored = snap.user_extension(oid).map(|e| (e.version.clone(), e.namespace));
        let (current, namespace) = stored
            .or_else(|| snap.builtin_extensions().find(|e| e.oid == oid).map(|e| (e.version.to_string(), e.namespace)))
            .ok_or_else(|| crate::errors::cache_lookup_failed("extension", oid))?;
        let control = control(name).ok_or_else(|| PgError::internal(format!("extension \"{name}\" has no control data")))?;
        let target = version.unwrap_or(control.default_version());
        if target == current {
            self.notice(PgError::notice(format!("version \"{current}\" of extension \"{name}\" is already installed")));
            return Ok(None);
        }
        let index = |v: &str| control.versions.iter().position(|have| *have == v);
        // The update scripts only go forward.
        match (index(&current), index(target)) {
            (Some(from), Some(to)) if from < to => {
                let owner = self.current_user();
                Ok(Some(ExtensionPlan { control, version: to, from: Some(from), namespace, owner, missing: Vec::new() }))
            }
            _ => Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("extension \"{name}\" has no update path from version \"{current}\" to version \"{target}\""),
            )),
        }
    }

    /// What the update scripts between the versions of `plan` do.
    pub fn update_extension(&mut self, plan: &ExtensionPlan) -> Result<()> {
        let control = plan.control;
        let from = plan.from.ok_or_else(|| PgError::internal("extension update without a version to start from"))?;
        let (old, all) = (control.contents(from), control.contents(plan.version));
        let Some(Changes { add, families, dropped, dropped_fns }) = old.changes(&all) else {
            let (from, to) = (control.versions[from], control.versions[plan.version]);
            let what = format!("updating extension \"{}\" from version \"{from}\" to version \"{to}\"", control.name);
            return Err(PgError::unimplemented(LEASE, what));
        };
        let snap = self.snapshot()?;
        let mut extension = snap
            .user_extensions()
            .find(|e| e.name == control.name)
            .cloned()
            .ok_or_else(|| PgError::internal("the extension being updated is gone"))?;
        let mut x = self.installing(control, plan.namespace)?;
        for t in &old.types {
            let member = extension.members.iter().filter(|m| m.class == ObjClass::Type).find(|m| snap.type_obj(m.oid).is_some_and(|o| o.name == t.name));
            let missing = || PgError::new(SqlState::UNDEFINED_OBJECT, format!("type \"{}\" does not exist", t.name));
            x.own.push((t.name, member.ok_or_else(missing)?.oid));
        }
        if all.parallel && !old.parallel {
            // The script names each function, so one that was renamed or moved away fails the update.
            for spec in old.functions.iter().filter(|f| !dropped_fns.contains(f)) {
                let oid = self.script_function(&x, spec, &snap)?;
                self.alter_function_attrs(oid, &FunctionChanges { parallel: Some(spec.parallel), ..FunctionChanges::default() })?;
            }
        }
        if !dropped_fns.is_empty() {
            let gone: Vec<Oid> = dropped_fns.iter().map(|s| self.script_function(&x, s, &snap)).collect::<Result<_>>()?;
            extension.members.retain(|m| m.class != ObjClass::Proc || !gone.contains(&m.oid));
            self.put_ext(ExtObject::Extension(extension.clone()))?;
            let addrs: Vec<_> = gone.into_iter().map(ObjectAddress::proc).collect();
            self.drop_objects(&addrs, DropBehavior::Restrict)?;
        }
        self.install_contents(&mut x, &add, &all)?;
        for family in &families {
            if !family.removed.is_empty() {
                let items: Vec<_> = family
                    .removed
                    .iter()
                    .map(|(number, _, left, right, _)| OpFamilyDropSpec { is_operator: true, number: *number, types: vec![x.type_name(left), x.type_name(right)] })
                    .collect();
                self.alter_opfamily_drop(&x.qname(family.name), family.method, &items)?;
            }
            let items = family_items(&x, &family.operators, &family.functions, &all);
            self.alter_opfamily_add(&x.qname(family.name), family.method, &items)?;
        }
        extension.members.append(&mut x.members);
        extension.version = control.versions[plan.version].to_string();
        extension.relocatable = control.relocatable;
        let mut targets = Vec::new();
        for o in dropped {
            let typed = |n: &str| (!n.is_empty()).then(|| x.type_name(n));
            targets.push(OperRef { name: x.qname(o.name), left: typed(o.left), right: typed(o.right) });
        }
        if targets.is_empty() {
            return self.put_ext(ExtObject::Extension(extension));
        }
        // They stop being members first: a member cannot be dropped by itself.
        let env = self.env()?;
        let mut gone = Vec::new();
        for target in &targets {
            gone.extend(super::ext_operator::lookup_oper_with_args(&env, target, false)?);
        }
        extension.members.retain(|m| m.class != ObjClass::Operator || !gone.contains(&m.oid));
        self.put_ext(ExtObject::Extension(extension))?;
        self.drop_operators(false, &targets, false)
    }

    /// The function of the extension's schema that an update script names as `spec` declares it: by name
    /// and input types.
    fn script_function(&mut self, x: &Installing, spec: &FunctionSpec, snap: &CatalogSnapshot) -> Result<Oid> {
        let input = |mode: &ArgMode| !matches!(mode, ArgMode::Out | ArgMode::Table);
        let declared = spec.args.iter().filter(|(_, _, mode)| !matches!(mode, b'o' | b't'));
        let declared = declared.map(|(ty, _, _)| self.script_type(x, ty)).collect::<Result<Vec<_>>>()?;
        let found = snap.data().functions.values().find(|f| {
            f.namespace == x.namespace
                && f.name == spec.name
                && f.args.iter().filter(|a| input(&a.mode)).map(|a| a.type_oid).eq(declared.iter().copied())
        });
        match found {
            Some(f) => Ok(f.oid),
            None => {
                let signature = super::function::funcname_signature(&self.env()?, spec.name, &declared)?;
                Err(crate::errors::function_does_not_exist(&signature))
            }
        }
    }

    /// Make the objects `add`, which belong to `all`.
    fn install_contents(&mut self, x: &mut Installing, add: &Contents, all: &Contents) -> Result<()> {
        let Contents { types, functions, operators, .. } = add;
        let namespace = x.namespace;
        for t in types {
            self.check_type_name_free(namespace, t.name)?;
            let oid = self.put_shell_type(namespace, t.name)?;
            x.own.push((t.name, oid));
            x.members.push(ObjectAddress::type_(oid));
        }
        // I/O functions come first, while their types are still shells.
        let io = |name: &str| types.iter().any(|t| t.io.contains(&name));
        for spec in functions.iter().filter(|s| io(s.name)) {
            self.install_function(x, spec, all.parallel)?;
        }
        for t in types {
            self.install_type(x, t)?;
        }
        for spec in functions.iter().filter(|s| !io(s.name)) {
            self.install_function(x, spec, all.parallel)?;
        }
        for o in operators {
            let oid = self.create_operator(&x.qname(o.name), &operator_definition(x, o, all))?;
            x.members.push(ObjectAddress::new(ObjClass::Operator, oid));
        }
        for a in &add.aggregates {
            let ty = x.type_name(a.ty);
            let arg = AggArgSpec { name: String::new(), ty: ty.clone(), mode: b'i', explicit_mode: false };
            let args = AggArgsSpec { args: vec![arg], order_by_at: -1, star: false };
            let function = DefVal::Type { tn: ty.clone(), setof: false, qname: Some(x.qname(a.transfn)) };
            let defs = [
                def("sfunc", function.clone()),
                def("stype", DefVal::Type { tn: ty, setof: false, qname: None }),
                def("combinefunc", function),
                def("sortop", DefVal::Oper(x.qname(a.sortop))),
                def("parallel", DefVal::Str("safe".to_string())),
            ];
            let oid = self.create_aggregate(false, &x.qname(a.name), Some(&args), &defs)?;
            x.members.push(ObjectAddress::proc(oid));
        }
        for c in &add.casts {
            let (source, target) = (x.type_name(c.source), x.type_name(c.target));
            let function = (!c.function.is_empty()).then(|| FuncRef { name: x.qname(c.function), args: Some(vec![source.clone()]) });
            let oid = self.create_cast(&source, &target, function.as_ref(), false, c.context)?;
            x.members.push(ObjectAddress::new(ObjClass::Cast, oid));
        }
        for c in &add.opclasses {
            self.install_opclass(x, c, all)?;
        }
        Ok(())
    }

    fn install_opclass(&mut self, x: &mut Installing, spec: &OpClassSpec, all: &Contents) -> Result<()> {
        let mut items = family_items(x, &spec.operators.iter().collect::<Vec<_>>(), &spec.functions.iter().collect::<Vec<_>>(), all);
        if !spec.storage.is_empty() {
            items.push(OpClassItemSpec::Storage(x.type_name(spec.storage)));
        }
        let name = x.qname(spec.name);
        let oid = self.create_opclass(&name, spec.default, &x.type_name(spec.ty), spec.method, None, &items)?;
        let family = self.snapshot()?.user_opclass(oid).map(|c| c.family);
        let family = family.ok_or_else(|| crate::errors::cache_lookup_failed("operator class", oid))?;
        x.members.push(ObjectAddress::new(ObjClass::OpFamily, family));
        x.members.push(ObjectAddress::new(ObjClass::OpClass, oid));
        Ok(())
    }

    fn script_type(&mut self, x: &Installing, name: &str) -> Result<Oid> {
        if let Some((_, oid)) = x.own.iter().find(|(n, _)| *n == name) {
            return Ok(*oid);
        }
        let env = self.env()?;
        super::ext_operator::resolve_tn(&env, &x.type_name(name))
    }

    fn install_function(&mut self, x: &mut Installing, spec: &'static FunctionSpec, parallel: bool) -> Result<()> {
        let mut args = Vec::new();
        for (ty, name, mode) in spec.args {
            let mode = match mode {
                b'o' => ArgMode::Out,
                b'b' => ArgMode::InOut,
                b'v' => ArgMode::Variadic,
                b't' => ArgMode::Table,
                _ => ArgMode::In,
            };
            args.push(FuncArg { name: name.to_string(), type_oid: self.script_type(x, ty)?, mode, default: None });
        }
        if !spec.defaults.is_empty() {
            let in_indices: Vec<usize> = args
                .iter()
                .enumerate()
                .filter(|(_, a)| matches!(a.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic))
                .map(|(i, _)| i)
                .collect();
            let start = in_indices.len().saturating_sub(spec.defaults.len());
            for (idx, sql) in in_indices[start..].iter().zip(spec.defaults.iter()) {
                args[*idx].default = Some(StoredExpr { sql: (*sql).to_string(), ..StoredExpr::default() });
            }
        }
        let function = Function {
            probin: None,
            oid: 0,
            name: spec.name.to_string(),
            namespace: x.namespace,
            owner: self.current_user(),
            kind: FuncKind::Function,
            language: if spec.internal { builtin::LANG_INTERNAL } else { builtin::LANG_C },
            args,
            ret: self.script_type(x, spec.ret)?,
            retset: spec.retset,
            volatility: match spec.volatility {
                b'i' => FuncVolatility::Immutable,
                b's' => FuncVolatility::Stable,
                _ => FuncVolatility::Volatile,
            },
            strict: spec.strict,
            security_definer: false,
            leakproof: false,
            parallel: if parallel { spec.parallel } else { b'u' },
            cost: 1.0,
            rows: if spec.retset { 1000.0 } else { 0.0 },
            body: spec.symbol.to_string(),
            sql_body: None,
            extensions: Vec::new(),
            config: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
            support: 0,
        };
        let oid = self.store_function(&function, false)?;
        x.members.push(ObjectAddress::proc(oid));
        Ok(())
    }

    /// Turn the shell type into the extension's base type.
    fn install_type(&mut self, x: &Installing, spec: &TypeSpec) -> Result<()> {
        let env = self.env()?;
        let Some((_, oid)) = x.own.iter().find(|(n, _)| *n == spec.name) else {
            return Err(PgError::internal("extension type has no shell"));
        };
        let shell = env.snapshot().type_obj(*oid).ok_or_else(|| crate::errors::cache_lookup_failed("type", *oid))?.clone();
        let mut ids = [0; 4];
        let mut symbols: [String; 4] = Default::default();
        for (i, name) in spec.io.iter().enumerate() {
            if name.is_empty() {
                continue;
            }
            let found = x.members.iter().find_map(|m| {
                let f = env.snapshot().function(m.oid)?;
                if f.name != *name {
                    return None;
                }
                // Match I/O functions by signature so overloaded names (e.g. isn's ean13_out/isn_out)
                // resolve to the right type's overload.
                let matches_sig = match i {
                    0 | 2 => f.ret == *oid,
                    _ => f.args.first().is_some_and(|a| a.type_oid == *oid),
                };
                matches_sig.then(|| (f.oid, f.body.clone()))
            });
            (ids[i], symbols[i]) =
                found.ok_or_else(|| PgError::unimplemented(LEASE, format!("extension type function {name}")))?;
        }
        let [input, output, receive, send] = ids;
        let [input_symbol, output_symbol, receive_symbol, send_symbol] = symbols;
        let base = BaseTypeDef {
            typmod_in: 0,
            typmod_out: 0,
            analyze: 0,
            subscript: 0,
            input,
            output,
            receive,
            send,
            input_symbol,
            output_symbol,
            receive_symbol,
            send_symbol,
            len: spec.len,
            byval: false,
            category: spec.category,
            preferred: false,
            delim: b',',
            elem: 0,
            align: spec.align,
            storage: spec.storage,
            collation: if spec.collatable { pgarbor_types::oids::DEFAULT_COLLATION } else { 0 },
            default: None,
        };
        let array_type = self.new_oid()?;
        let snap = self.snapshot()?;
        let array_name = naming::choose_array_type_name(&snap, x.namespace, spec.name, &[])?;
        self.put(CatalogObject::Type(TypeObj {
            array_type,
            array_type_name: non_canonical_array_name(spec.name, array_name),
            def: TypeDef::Base(Box::new(base)),
            ..shell
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::CONTROLS;
    use std::collections::BTreeMap;
    use std::path::Path;

    /// Pinned `trusted` flags from PostgreSQL 18.7 `contrib/**/*.control` and
    /// `src/pl/plpgsql/src/plpgsql.control` (missing `trusted = true` defaults to `false`).
    const PG18_TRUSTED: &[(&str, bool)] = &[
        ("amcheck", false), ("autoinc", false), ("bloom", false),
        ("btree_gin", true), ("btree_gist", true), ("citext", true),
        ("cube", true), ("dblink", false), ("dict_int", true),
        ("dict_xsyn", false), ("earthdistance", false), ("file_fdw", false),
        ("fuzzystrmatch", true), ("hstore", true), ("insert_username", false),
        ("intagg", false), ("intarray", true), ("isn", true),
        ("lo", true), ("ltree", true), ("moddatetime", false),
        ("pageinspect", false), ("pg_buffercache", false), ("pg_freespacemap", false),
        ("pg_logicalinspect", false), ("pg_prewarm", false), ("pg_stat_statements", false),
        ("pg_surgery", false), ("pg_trgm", true), ("pg_visibility", false),
        ("pg_walinspect", false), ("pgcrypto", true), ("pgrowlocks", false),
        ("pgstattuple", false), ("plpgsql", true), ("postgres_fdw", false),
        ("refint", false), ("seg", true), ("sslinfo", false),
        ("tablefunc", true), ("tcn", true), ("tsm_system_rows", true),
        ("tsm_system_time", true), ("unaccent", true), ("uuid-ossp", true),
        ("xml2", false),
    ];

    /// Bundled third-party extensions not shipped in PostgreSQL 18.7 core/contrib.
    const EXTERNAL_EXTENSIONS: &[(&str, bool)] = &[
        ("pg_cron", false), ("pg_jsonschema", true), ("pg_net", false),
        ("pgjwt", true), ("supabase_vault", true), ("vector", true),
    ];

    fn parse_control_trusted(path: &Path) -> bool {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => panic!("cannot read {}: {e}", path.display()),
        };
        let mut trusted = false;
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if let Some(val) = line.strip_prefix("trusted")
                && let Some(val) = val.trim_start().strip_prefix('=')
            {
                trusted = val.trim() == "true";
            }
        }
        trusted
    }

    fn collect_controls(dir: &Path, out: &mut BTreeMap<String, bool>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_controls(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("control")
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                out.insert(stem.to_string(), parse_control_trusted(&path));
            }
        }
    }

    #[test]
    fn contrib_trusted_flags_match_pg18() {
        let mut expected: BTreeMap<&str, bool> = BTreeMap::new();
        for &(name, trusted) in PG18_TRUSTED.iter().chain(EXTERNAL_EXTENSIONS.iter()) {
            assert!(expected.insert(name, trusted).is_none(), "duplicate extension entry: {name}");
        }
        assert_eq!(CONTROLS.len(), 52, "expected 52 bundled extensions");
        assert_eq!(CONTROLS.len(), expected.len(), "every extension must be classified");

        for ctrl in CONTROLS {
            let &want = expected
                .get(ctrl.name)
                .unwrap_or_else(|| panic!("extension {} missing from parity table", ctrl.name));
            assert_eq!(
                ctrl.trusted, want,
                "extension {} trusted flag mismatch: got {}, expected {}",
                ctrl.name, ctrl.trusted, want
            );
        }

        // Cross-check directly against the local PostgreSQL 18.7 source tree when present.
        let pg_root = Path::new("/Users/allie/Develop/pgarbor/.claude/swarm/downloads/pg187/postgresql-18.7");
        if pg_root.is_dir() {
            let mut from_pg = BTreeMap::new();
            collect_controls(&pg_root.join("contrib"), &mut from_pg);
            let plpgsql_ctrl = pg_root.join("src/pl/plpgsql/src/plpgsql.control");
            if plpgsql_ctrl.is_file() {
                from_pg.insert("plpgsql".to_string(), parse_control_trusted(&plpgsql_ctrl));
            }
            for &(name, pinned_trusted) in PG18_TRUSTED {
                let &pg_trusted = from_pg
                    .get(name)
                    .unwrap_or_else(|| panic!("PG 18.7 control file missing for {name}"));
                assert_eq!(
                    pg_trusted, pinned_trusted,
                    "pinned table disagrees with PG 18.7 control file for {name}"
                );
            }
        }
    }

    #[test]
    fn bloom_am_and_opclasses_install_and_drop() -> pgarbor_common::Result<()> {
        use super::super::ext_spec::{FuncRef, OpClassItemSpec, QName};
        use crate::testing;
        use pgarbor_types::names::TypeName;

        let (mut kv, env) = testing::bootstrapped()?;
        let before = env.snapshot().clone();
        let mut plan_out = None;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let plan = t.plan_extension(false, "bloom", None, None, false)?.expect("plan");
            let _sql = t.install_extension(&plan)?;
            plan_out = Some(plan);
            Ok(())
        })?;
        let plan = plan_out.expect("plan captured");
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let am = t.create_access_method("bloom", true, &QName::new(None, "blhandler"))?;
            let e = t.env()?;
            assert!(crate::index_am::is_bloom_am(&e, am));
            assert!(crate::index_am::method_of(&e, am).is_none());

            let tn = |name: &str| TypeName { schema: None, name: name.into(), quoted: false, typmods: Vec::new(), deferred_typmod: None, array_dims: 0, interval_range: None };
            let int4_tn = tn("int4");
            let text_tn = tn("text");
            let eq = QName::new(None, "=");
            t.create_opclass(
                &QName::new(None, "int4_ops"),
                true,
                &int4_tn,
                "bloom",
                None,
                &[
                    OpClassItemSpec::Operator { number: 1, op: eq.clone(), types: Some((Some(int4_tn.clone()), Some(int4_tn.clone()))), order_family: None },
                    OpClassItemSpec::Function { number: 1, types: None, func: FuncRef { name: QName::new(None, "hashint4"), args: Some(vec![int4_tn.clone()]) } },
                ],
            )?;
            t.create_opclass(
                &QName::new(None, "text_ops"),
                true,
                &text_tn,
                "bloom",
                None,
                &[
                    OpClassItemSpec::Operator { number: 1, op: eq, types: Some((Some(text_tn.clone()), Some(text_tn.clone()))), order_family: None },
                    OpClassItemSpec::Function { number: 1, types: None, func: FuncRef { name: QName::new(None, "hashtext"), args: Some(vec![text_tn.clone()]) } },
                ],
            )?;
            // PG bloom supports only proc 1 (hash) and proc 2 (options); proc 3 must be rejected.
            let bad = t.create_opclass(
                &QName::new(None, "bad_int4_ops"),
                false,
                &int4_tn,
                "bloom",
                None,
                &[OpClassItemSpec::Function { number: 3, types: None, func: FuncRef { name: QName::new(None, "hashint4"), args: Some(vec![int4_tn.clone()]) } }],
            );
            assert!(bad.is_err(), "bloom must reject support function number 3");
            t.adopt_script_objects(&plan, &before)
        })?;
        assert!(env.access_method_oid("bloom").is_some());
        let (_, env) = testing::run(&mut kv, &env, |t| t.drop_extensions(false, &["bloom".into()], false))?;
        assert!(env.access_method_oid("bloom").is_none());
        assert!(env.extension_oid("bloom").is_none());
        Ok(())
    }

    #[test]
    fn isn_types_wire_distinct_output_oids_and_symbols() -> pgarbor_common::Result<()> {
        use crate::model::TypeDef;
        use crate::testing;
        use std::collections::BTreeSet;

        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let plan = t.plan_extension(false, "isn", None, None, false)?.expect("plan");
            let _sql = t.install_extension(&plan)?;
            Ok(())
        })?;
        let snap = env.snapshot();
        let expected = [
            ("ean13", "ean13_out"),
            ("isbn13", "isbn13_out"),
            ("ismn13", "ismn13_out"),
            ("issn13", "issn13_out"),
            ("isbn", "isbn_out"),
            ("ismn", "ismn_out"),
            ("issn", "issn_out"),
            ("upc", "upc_out"),
        ];
        let mut seen_oids = BTreeSet::new();
        for (ty_name, sym) in expected {
            let ty = snap
                .data()
                .types
                .values()
                .find(|t| t.name == ty_name)
                .unwrap_or_else(|| panic!("type {ty_name} missing"));
            let TypeDef::Base(base) = &ty.def else {
                panic!("type {ty_name} is not base");
            };
            assert_eq!(base.output_symbol, sym, "wrong output_symbol for {ty_name}");
            assert!(seen_oids.insert(base.output), "duplicate typoutput OID for {ty_name}");
            let out_fn = snap.function(base.output).expect("output function exists");
            assert_eq!(out_fn.args.first().map(|a| a.type_oid), Some(ty.oid), "output fn arg type mismatch for {ty_name}");
        }
        Ok(())
    }

    #[test]
    fn adopt_script_objects_covers_namespaces_sequences_and_indexes() -> pgarbor_common::Result<()> {
        use crate::ddl::spec::{ColumnSpec, CreateSequenceSpec, CreateTableSpec};
        use crate::model::{ObjClass, ObjectAddress, Persistence, RelKind};
        use crate::testing;
        use pgarbor_types::TypeId;

        let (mut kv, env) = testing::bootstrapped()?;
        // Pre-existing table to test adopting a standalone index added to it.
        let mut existing_tbl_out = None;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let tbl = t.create_table(&CreateTableSpec {
                namespace: 2200,
                name: "preexisting".into(),
                owner: 10,
                kind: RelKind::Table,
                persistence: Persistence::Permanent,
                columns: vec![ColumnSpec::new("id", TypeId::INT4)],
                constraints: Vec::new(),
                options: Vec::new(),
                if_not_exists: false,
                inherits: Vec::new(),
                extra: Default::default(),
            })?;
            existing_tbl_out = Some(tbl.expect("created").table);
            Ok(())
        })?;
        let existing_tbl = existing_tbl_out.expect("existing table");
        let before = env.snapshot().clone();
        let mut plan_out = None;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let plan = t.plan_extension(false, "pg_cron", None, None, false)?.expect("plan");
            let _sql = t.install_extension(&plan)?;
            plan_out = Some(plan);
            Ok(())
        })?;
        let plan = plan_out.expect("plan captured");
        let mut created_out = None;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let ns_oid = t.create_schema("cron_test_ns", 10, false)?.expect("ns");
            let seq_oid = t
                .create_sequence(&CreateSequenceSpec {
                    namespace: ns_oid,
                    name: "jobid_seq".into(),
                    owner: 10,
                    persistence: Persistence::Permanent,
                    options: Default::default(),
                    owned_by: None,
                    if_not_exists: false,
                })?
                .expect("seq");
            let owned_seq_oid = t
                .create_sequence(&CreateSequenceSpec {
                    namespace: 2200,
                    name: "preexisting_id_seq".into(),
                    owner: 10,
                    persistence: Persistence::Permanent,
                    options: Default::default(),
                    owned_by: Some((existing_tbl, 1)),
                    if_not_exists: false,
                })?
                .expect("owned seq");
            let idx_oid = t.new_oid()?;
            t.put(crate::model::CatalogObject::Index(crate::model::Index {
                oid: idx_oid,
                name: "preexisting_id_idx".into(),
                table: existing_tbl,
                namespace: 2200,
                owner: 10,
                persistence: Persistence::Permanent,
                method: crate::model::IndexMethod::Btree,
                user_am: 0,
                unique: false,
                nulls_not_distinct: false,
                primary: false,
                exclusion: false,
                immediate: true,
                clustered: false,
                replident: false,
                constraint: None,
                n_key_columns: 1,
                keys: vec![crate::model::IndexKey {
                    column: Some(1),
                    expr: None,
                    name: "id".into(),
                    type_id: TypeId::INT4,
                    collation: 0,
                    expr_collation: 0,
                    opclass: 1978,
                    opclass_options: Vec::new(),
                    descending: false,
                    nulls_first: false,
                    stat_target: None,
                    entry_collation: 0,
                }],
                predicate: None,
                options: Vec::new(),
                valid: true,
                state: crate::model::IndexState::Ready,
                parent: 0,
                tablespace: 0,
                filenode: 0,
                citext_by_ctype: true,
                checked_with: 0,
                keys_by_opclass: true,
            }))?;
            t.adopt_script_objects(&plan, &before)?;
            created_out = Some((ns_oid, seq_oid, owned_seq_oid, idx_oid));
            Ok(())
        })?;
        let (ns_oid, seq_oid, owned_seq_oid, idx_oid) = created_out.expect("created");
        let snap = env.snapshot();
        let ext = snap.user_extensions().find(|e| e.name == "pg_cron").expect("pg_cron");
        assert!(ext.members.contains(&ObjectAddress::new(ObjClass::Namespace, ns_oid)));
        assert!(ext.members.contains(&ObjectAddress::relation(seq_oid)));
        assert!(ext.members.contains(&ObjectAddress::relation(owned_seq_oid)));
        assert!(ext.members.contains(&ObjectAddress::relation(idx_oid)));

        let (_, env) = testing::run(&mut kv, &env, |t| t.drop_extensions(false, &["pg_cron".into()], false))?;
        let snap = env.snapshot();
        assert!(snap.namespace(ns_oid).is_none());
        assert!(snap.sequence(seq_oid).is_none());
        assert!(snap.sequence(owned_seq_oid).is_none());
        assert!(snap.index(idx_oid).is_none());
        Ok(())
    }

    #[test]
    fn supabase_vault_metadata_and_extschema_substitution() -> pgarbor_common::Result<()> {
        use crate::testing;

        let ctrl = CONTROLS.iter().find(|c| c.name == "supabase_vault").expect("supabase_vault");
        assert!(!ctrl.relocatable, "supabase_vault must not be relocatable");
        assert!(ctrl.trusted, "supabase_vault remains trusted per PG control metadata");
        let create_sql = ctrl.sql.iter().find(|s| s.contains("FUNCTION vault.create_secret")).expect("create_secret");
        let update_sql = ctrl.sql.iter().find(|s| s.contains("FUNCTION vault.update_secret")).expect("update_secret");
        assert!(create_sql.contains("SECURITY DEFINER"));
        assert!(update_sql.contains("SECURITY DEFINER"));

        let (mut kv, env) = testing::bootstrapped()?;
        let mut ns_oid_out = None;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            ns_oid_out = Some(t.create_schema("My Ext", 10, false)?.expect("ns"));
            Ok(())
        })?;
        let ns_oid = ns_oid_out.expect("ns_oid");
        let mut plan_out = None;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            plan_out = Some(t.plan_extension(false, "pg_freespacemap", Some("My Ext"), None, false)?.expect("plan"));
            Ok(())
        })?;
        let plan = plan_out.expect("plan");
        assert_eq!(
            plan.substitute_extschema(&env, "SELECT @extschema@.pg_freespace(rel, 0)")?,
            r#"SELECT "My Ext".pg_freespace(rel, 0)"#
        );
        assert_eq!(plan.namespace, ns_oid);
        Ok(())
    }

    #[test]
    fn plpgsql_requires_and_postgres_fdw_1_1_to_1_2_update() -> pgarbor_common::Result<()> {
        use crate::testing;
        let plpgsql_exts = ["amcheck", "pg_buffercache", "pg_freespacemap", "pg_prewarm", "pg_visibility", "pgrowlocks", "pgstattuple", "sslinfo"];
        for name in plpgsql_exts {
            let ctrl = CONTROLS.iter().find(|c| c.name == name).expect("control");
            assert!(ctrl.requires.contains(&"plpgsql"), "{name} must require plpgsql");
        }
        let (mut kv, env) = testing::bootstrapped()?;
        // Without plpgsql, CREATE EXTENSION fails cleanly; CASCADE plans installing plpgsql first.
        let (_, env) = testing::run(&mut kv, &env, |t| t.drop_extensions(false, &["plpgsql".into()], false))?;
        let _ = testing::run(&mut kv, &env, |t| {
            let err = t.plan_extension(false, "amcheck", None, None, false).err().expect("missing plpgsql");
            assert!(err.message.contains("required extension \"plpgsql\" is not installed"), "got {}", err.message);
            let plan = t.plan_extension(false, "amcheck", None, None, true)?.expect("cascade plan");
            assert_eq!(plan.missing, vec!["plpgsql"]);
            Ok(())
        })?;
        // Install postgres_fdw 1.1 and verify ALTER EXTENSION UPDATE TO '1.2' replaces get_connections.
        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let plan = t.plan_extension(false, "postgres_fdw", None, Some("1.1"), false)?.expect("plan 1.1");
            t.install_extension(&plan)?;
            Ok(())
        })?;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let upd = t.plan_extension_update("postgres_fdw", Some("1.2"))?.expect("plan 1.1->1.2");
            t.update_extension(&upd)
        })?;
        let snap = env.snapshot();
        let ext = snap.user_extensions().find(|e| e.name == "postgres_fdw").expect("postgres_fdw");
        assert_eq!(ext.version, "1.2");
        let conns: Vec<_> = snap.data().functions.values().filter(|f| f.name == "postgres_fdw_get_connections").collect();
        assert_eq!(conns.len(), 1, "old 0-arg postgres_fdw_get_connections must be dropped");
        assert_eq!(conns[0].body, "postgres_fdw_get_connections_1_2");
        assert_eq!(conns[0].args.iter().filter(|a| a.mode == crate::model::ArgMode::In).count(), 1);
        Ok(())
    }
}
