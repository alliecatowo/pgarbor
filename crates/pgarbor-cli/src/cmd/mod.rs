//! Command implementations. One module per command; each exposes `run(ctx, args) -> CliResult<Exit>`.
//! `mod.rs` is a frozen index, not leased.
pub mod branch;
pub mod compact;
pub mod completions;
pub mod doctor;
pub mod dump;
pub mod dump_data;
mod dump_extras;
mod dump_objects;
pub mod exec;
pub mod import;
pub mod init;
pub mod inspect;
pub mod man;
pub mod serve;
pub mod shell;
pub mod shell_meta;
pub mod status;
pub mod verify;
pub mod version;
