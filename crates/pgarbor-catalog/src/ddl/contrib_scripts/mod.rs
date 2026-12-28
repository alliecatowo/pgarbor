//! Object lists of the bundled extensions' install scripts, as PostgreSQL 18's catalogs record them.
//! `versions` counts from the first version in the extension's control data (`contrib::CONTROLS`).

pub(super) mod btree_gin;
pub(super) mod btree_gist;
pub(super) mod citext;
pub(super) mod cube;
pub(super) mod dblink;
pub(super) mod earthdistance;
pub(super) mod file_fdw;
pub(super) mod fuzzystrmatch;
pub(super) mod hstore;
pub(super) mod intarray;
pub(super) mod ltree;
pub(super) mod pg_trgm;
pub(super) mod pgcrypto;
pub(super) mod tablefunc;
pub(super) mod uuid_ossp;
pub(super) mod xml2;
pub(super) mod dict_int;
pub(super) mod dict_xsyn;
pub(super) mod unaccent;
pub(super) mod lo;
pub(super) mod tcn;
pub(super) mod moddatetime;
pub(super) mod autoinc;
pub(super) mod insert_username;
pub(super) mod refint;
pub(super) mod isn;
pub(super) mod seg;
pub(super) mod tsm_system_rows;
pub(super) mod tsm_system_time;
pub(super) mod pg_stat_statements;
pub(super) mod bloom;
pub(super) mod intagg;
pub(super) mod postgres_fdw;
pub(super) mod vector;
