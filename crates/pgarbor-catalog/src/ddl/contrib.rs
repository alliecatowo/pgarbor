//! The bundled extensions: their control data and the installer that runs an extension's object
//! list through the ordinary DDL paths, recording what it made as members. PostgreSQL ships these
//! as `contrib` modules (`*.control` plus SQL scripts); PGArbor's C functions are built in
//! (`pgarbor_types::contrib`). Lease CAT-EXT-05.
#[path = "contrib_plan.rs"]
mod contrib_plan;
#[path = "contrib_install.rs"]
mod contrib_install;

use super::contrib_scripts as scripts;
use self::contrib_plan::NOTHING;
pub(crate) use self::contrib_plan::{
    cast, f, f_defaults, op, AggSpec, Control, FnAttrs, FunctionSpec, OpClassSpec, OpMeta, OperatorSpec, Script,
    TypeSpec,
};
pub use self::contrib_plan::ExtensionPlan;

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

#[cfg(test)]
#[path = "contrib_tests.rs"]
mod tests;
