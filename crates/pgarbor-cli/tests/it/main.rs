//! Tests that drive the `pgarbor` binary. Each linked test binary costs about 70 MB, so add tests
//! as a module here. In-process `run_with` tests go in `../in_process`: a test that opens a database
//! in this process races with another thread's fork, which briefly inherits the file lock.

#[path = "../process_support/mod.rs"]
mod support;

mod assignment_targets;
mod branch_error_hints;
mod branch_process_e2e;
mod cli_22;
mod data_dx_cli;
mod ddl_followups;
mod exec_flags;
mod explain_usage;
mod help_descriptions;
mod import_failures;
mod mcp_cli;
mod migrate_cli;
mod process_lifecycle;
mod replication_cli;
mod serve_branch_commands_e2e;
mod serve_branch_exec_e2e;
mod serve_settings;
mod sql_roundtrip;
mod dump_objects;
mod stored_expr_text;
mod view_join_alias;
mod row_unknown;
mod view_record_fields;
mod shell_return_types;
mod returned_values;
mod view_sql_syntax;
mod sqljson;
mod shell_base_io;
mod shell_psql;
mod shell_pty;
mod shell_piped;
mod replica_identity_footer;
mod sugar_suggest;
#[cfg(unix)]
mod branch_list_served;
