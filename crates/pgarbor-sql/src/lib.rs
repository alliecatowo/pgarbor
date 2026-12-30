//! PGArbor SQL front end: `sqlparser` 0.63 adapter, binder, bound IR and deparser.
//!
//! CONTRACT: everything marked `// CONTRACT` is frozen at `contracts-v1`; see
//! `contracts/crates/pgarbor-sql.md` for the design.
//!
//! ## Pipeline
//! ```text
//! &str --parser::parse--> Vec<RawStatement> --binder::bind(&BindContext)--> BindOutput
//!        (whole string first, 42601)             (per statement, at execution time)
//!   BindOutput { statement: BoundStatement, param_types, notices }
//! ```
//! ## Module map
//! | area | modules | role |
//! |---|---|---|
//! | text -> AST | [`parser`], [`parser_extra`], [`extra_stmt`], [`syntax_error`], [`classify`], [`source`] | tokenizing, statement splitting, PG-style syntax errors, per-variant classification |
//! | bound IR | [`ir`] | `BoundStatement`, `BoundQuery`, `BoundExpr` (typed, name resolved) + traversal helpers |
//! | binder | [`binder`] | name resolution, type resolution/coercion, parameter inference, grouping rules, DDL specs |
//! | deparse | [`deparse`], [`rewrite`] | canonical `pg_get_expr` / `pg_get_viewdef` text; catalog `ExprRewriter` |
//! | shared | [`names`], [`diag`] | identifier folding, PG-exact parse-analysis errors |
#![allow(clippy::too_many_arguments)]

pub mod binder;
pub use binder::scope::TABLEOID_ATTNUM;
pub mod classify;
pub mod deparse;
pub mod diag;
pub mod expr_syntax;
pub mod ext_stmt;
pub mod extra_stmt;
pub mod fk_set_opts;
pub mod identity_opts;
mod legacy_strings;
pub mod ir;
pub mod jumble;
pub mod locking;
mod nesting;
pub mod names;
mod operator_cuts;
mod added_column_options;
pub mod nodetree;
pub mod parser;
pub mod parser_extra;
mod parser_from_expr;
pub mod parser_hier;
mod parser_opclass;
pub mod parser_returning;
pub mod parser_sqljson;
pub mod parser_xml;
pub mod plpgsql;
pub mod predicate;
pub mod printer;
pub mod rewrite;
pub mod rule_syntax;
pub mod schema_elements;
pub mod source;
pub mod strict_check;
pub mod syntax_error;
pub mod lex;
pub mod trigger_stmt;
mod foreign_alter;
pub mod foreign_table;
pub mod table_layout;
pub mod temporal_keys;
pub mod view_trailer_opts;

pub use binder::{bind, bind_keeping_notices, BindContext, BindOutput, BindSession};
pub use ir::{BoundExpr, BoundQuery, BoundStatement, ExprKind};
pub use parser::{parse, parse_client, Lexing, parse_expr_text, parse_one, parse_in, parse_routine_body, parse_routine_body_in, Parsed, RawStatement};
pub use source::SourceMap;
