//! One test binary for this crate: each linked binary costs about 60 MB. Add new tests as a module here.

#[path = "../support/mod.rs"]
mod support;

mod agg_distinct_order;
mod branch_fork_point;
mod branch_live_contract;
mod branch_reset_recovery;
mod branch_since_fork;
mod create_table_like;
mod cte_scope_contract;
mod enum_array_hash;
mod enum_rename_persistence;
mod enum_uncommitted_label;
mod group_by_row;
mod hash_record_array;
mod inheritance_not_null;
mod large_objects;
mod record_shape_paths;
mod record_shape_reassign;
mod rename_stored_text;
mod sql_analyze_statistics;
mod sql_branch_admin;
mod sql_branch_contract;
mod sql_branch_listing;
mod sql_cluster_semantics;
mod sql_compaction;
mod sql_concurrency_contract;
mod sql_cte_row_events;
mod sql_deferred_constraints;
mod sql_detach_export_handles;
mod sql_domain_literal_checks;
mod sql_event_triggers;
mod sql_fault_recovery;
mod sql_file_durability;
mod sql_geometry_subscript_update;
mod sql_matview_contract;
mod sql_stored_names;
mod sql_planner_targetlist;
mod sql_returning_old_new;
mod sql_role_revert;
mod sql_role_set_config;
mod sql_review_130;
mod sql_rules;
mod sql_security_definer;
mod sql_session_contract;
mod sql_statement_snapshot;
mod sql_text_search_config;
mod sql_typed_tables;
mod sql_user_casts;
mod sql_variadic_any_contract;
mod sql_variadic_contract;
mod sql_view_defaults;

mod sql_review_162c;
mod sql_review_163;
mod sql_review_164;
