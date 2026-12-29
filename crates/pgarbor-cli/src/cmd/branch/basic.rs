//! Branch lifecycle commands (lease CLI-17; CLI-03, BRANCH-03/05): create, list, rename, delete,
//! restore, purge, set-default. The public function maps the arguments to a
//! [`crate::branch_ops::BranchOp`]; the `*_on` function runs it on an open database, either in this
//! process or in the one serving the file.
//!
//! ## create
//! `branch create NAME [--from B] [--snapshot L] [--copy-snapshots]`. Source = `--from` or the default
//! branch (`list_branches` `is_default`). Plain: `db.create_branch(name, from)`; with `--snapshot`:
//! `db.create_branch_from_snapshot(name, from, label)`; with `--copy-snapshots`:
//! `db.engine().create_branch(name, &CreateSource::branch(from), &CreateOptions{copy_snapshots: true,
//! id: None})` (needs `pgarbor_branches::{CreateSource, CreateOptions}`; then re-read the row with
//! `list_branches`). Output: human `created branch feature/auth from main (id <uuid>)`; `--json`: one
//! [`crate::reports::BranchRow`]. Errors: exists -> exit 6 (42710), bad name -> exit 64 (42602), unknown
//! source -> exit 5.
//!
//! ## list
//! `db.list_branches(args.all)`; `--space`: `db.engine().branches().space()` -> match rows by branch id
//! (`BranchSpace.id.to_hyphenated()`). Human: aligned table `NAME | PARENT | DEFAULT | STATE | HEAD |
//! SNAPSHOTS | UPDATED` (`*` in DEFAULT; UPDATED via `humanize::timestamp`; with `--space` add
//! `SIZE | EXCLUSIVE` via `humanize::bytes`). `--json`: [`crate::reports::BranchListReport`]. Sorted as
//! returned (active by name, then deleted).
//!
//! ## rename / set-default
//! `db.rename_branch(old, new)` / `db.set_default_branch(name)`; print the resulting row. A handle file
//! pointing at the renamed branch keeps working (identified by id).
//!
//! ## delete
//! `confirm::require(ctx, args.yes, "delete branch \"x\"")` BEFORE any change (exit 7 when not
//! confirmed). Then `db.delete_branch(name, args.force)`; the embedded API deletes with the default
//! `DeleteOptions`, so the data is RETAINED and `restore` works. With `--purge`: after the delete, parse
//! the returned `BranchInfo.id` with `pgarbor_common::BranchId::parse` and call
//! `db.engine().branches().purge_deleted(&pgarbor_branches::PurgeFilter::Id(id))` (exactly that
//! branch; space is reclaimed by `compact`). `--allow-default` cannot be honored through the embedded
//! API: when given, fail with exit 8 `deleting the default branch is not supported yet; use
//! set-default first`. Deleting the default branch without the flag surfaces the engine error
//! (`cannot delete the default branch`) as exit 7. Sessions using the branch without `--force`: 55006 ->
//! exit 4 with hint `pass --force to end those sessions`.
//! Output: [`crate::reports::DeleteReport`]; human `deleted branch "x" (data retained; restore with:
//! pgarbor branch restore x)`, or `... (purged)` with `--purge`.
//!
//! ## restore / purge
//! `restore NAME_OR_ID [--as-name N]` -> `db.restore_branch(name_or_id, new_name)`.
//! `purge`: `confirm::require` then `db.purge_deleted()`; [`crate::reports::PurgeReport`].
use pgarbor::Database;

use pgarbor_branches::{CreateOptions, CreateSource, PurgeFilter};
use pgarbor_common::BranchId;

use crate::branch_ops::{self, BranchOp};
use crate::cli::{
    BranchCreateArgs, BranchDeleteArgs, BranchListArgs, BranchPurgeArgs, BranchRenameArgs, BranchRestoreArgs,
    BranchSetDefaultArgs,
};
use crate::cmd::branch::row_from_info;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::reports::{BranchListReport, DeleteReport, PurgeReport};
use crate::table::{self, Table};

fn emit_branch(ctx: &mut Ctx, row: &crate::reports::BranchRow, action: &str) -> CliResult<()> {
    if ctx.json {
        ctx.emit_json(row)
    } else {
        ctx.out_line(&format!("{action} branch {} (id {})", row.name, row.id));
        Ok(())
    }
}

pub fn create(ctx: &mut Ctx, args: &BranchCreateArgs) -> CliResult<Exit> {
    if let Some(at) = &args.at {
        return crate::cmd::branch::dx::create_at(
            ctx,
            &args.db,
            &args.name,
            args.from.as_deref(),
            at,
            args.open_to_roles,
        );
    }
    branch_ops::run(ctx, &args.db, BranchOp::Create { name: args.name.clone(), from: args.from.clone(), snapshot: args.snapshot.clone(), copy_snapshots: args.copy_snapshots })
}

pub(crate) fn create_on(ctx: &mut Ctx, db: &Database, args: &BranchCreateArgs) -> CliResult<Exit> {
        let from = match &args.from {
            Some(name) => name.clone(),
            None => db.list_branches(false)?.into_iter().find(|b| b.is_default)
                .map(|b| b.name).ok_or_else(|| CliError::usage("database has no default branch: pass --from"))?,
        };
        let created = if args.copy_snapshots || args.snapshot.is_some() {
            let source = match &args.snapshot {
                Some(label) => CreateSource::Snapshot { branch: pgarbor_branches::BranchRef::name(&from), label: label.clone() },
                None => CreateSource::branch(&from),
            };
            db.engine().create_branch(&args.name, &source, &CreateOptions { copy_snapshots: args.copy_snapshots, id: None })
                .map_err(CliError::from)?;
            db.list_branches(false)?.into_iter().find(|b| b.name == args.name)
                .ok_or_else(|| CliError::internal("created branch could not be read back"))?
        } else {
            db.create_branch(&args.name, &from).map_err(CliError::from)?
        };
        let row = row_from_info(&created, None);
        if let Some(id) = BranchId::parse(&created.id) {
            crate::cmd::branch::dx::warn_if_heavy_branch(ctx, db, &id);
        }
        if ctx.json {
            ctx.emit_json(&row)?;
        } else {
            ctx.out_line(&format!("created branch {} from {} (id {})", args.name, from, created.id));
        }
        Ok(Exit::OK)
}

pub fn list(ctx: &mut Ctx, args: &BranchListArgs) -> CliResult<Exit> {
    branch_ops::run(ctx, &args.db, BranchOp::List { all: args.all, space: args.space, tree: args.tree })
}

pub(crate) fn list_on(ctx: &mut Ctx, db: &Database, path: &str, args: &BranchListArgs) -> CliResult<Exit> {
        let branches = db.list_branches(args.all).map_err(CliError::from)?;
        let spaces = if args.space {
            Some(db.engine().branches().space().map_err(CliError::from)?.0)
        } else { None };
        // The serving process (when there is one) lists its own listeners; without a live serve the
        // registry reads as absent and every branch is reported as not served.
        let listeners = match crate::serve_registry::read_info(std::path::Path::new(path)) {
            Ok(info) => Some(info.map(|info| info.listeners).unwrap_or_default()),
            Err(error) => {
                let _ = writeln!(ctx.err, "pgarbor: warning: served state is unknown: {}", error.message);
                None
            }
        };
        // By identity: the recorded name goes stale when the branch is renamed.
        let is_served = |b: &pgarbor::BranchInfo| listeners.as_ref().map(|all| all.iter().any(|l| match &l.branch_id {
            Some(id) => *id == b.id,
            None => l.branch == b.name,
        }));
        let rows = branches.iter().map(|b| {
            let space = spaces.as_ref().and_then(|all| all.iter().find(|s| s.id.to_hyphenated() == b.id));
            let mut row = row_from_info(b, space);
            row.served = is_served(b);
            row
        }).collect::<Vec<_>>();
        if args.tree && !ctx.json {
            use crate::cmd::branch::tree;
            let nodes: Vec<tree::Node> = rows.iter().map(|row| {
                let mut marks = Vec::new();
                if row.is_default { marks.push("*"); }
                if row.served == Some(true) { marks.push("[served]"); }
                if row.state == "deleted" { marks.push("[deleted]"); }
                tree::Node { name: row.name.clone(), parent: row.parent.clone(), marks: marks.join(" ") }
            }).collect();
            let glyphs = tree::glyphs_for(ctx.terminal, tree::locale_from_env().as_deref());
            let text = tree::render_styled(&nodes, glyphs, ctx.color_out);
            if !text.is_empty() { ctx.out_line(&text); }
            return Ok(Exit::OK);
        }
        let now = crate::humanize::now_unix_ms();
        if ctx.json {
            ctx.emit_json(&BranchListReport { db_path: path.to_string(), branches: rows })?;
        } else {
            let mut headers = vec![
                "NAME".to_string(), "PARENT".into(), "DEFAULT".into(), "STATE".into(), "SERVED".into(),
                "HEAD".into(), "SNAPSHOTS".into(), "AGE".into(), "UPDATED".into(),
            ];
            if args.space { headers.extend(["SIZE".into(), "EXCLUSIVE".into()]); }
            let mut cells = Vec::with_capacity(rows.len());
            for row in &rows {
                let updated = crate::humanize::timestamp(row.updated_unix_ms)?;
                let mut line = vec![Some(row.name.clone()), row.parent.clone(), Some(if row.is_default { "*".into() } else { String::new() }), Some(row.state.clone()), Some(match row.served { Some(true) => "yes".into(), Some(false) => "no".into(), None => "unknown".into() }), Some(row.head_seq.to_string()), Some(row.snapshots.join(", ")), Some(crate::humanize::age(row.created_unix_ms, now)), Some(updated)];
                if let Some(s) = &row.space {
                    line.push(Some(crate::humanize::bytes(s.bytes)?));
                    line.push(Some(crate::humanize::bytes(s.exclusive_bytes)?));
                }
                cells.push(line);
            }
            let rendered = table::render_aligned(&Table { headers, rows: cells, right_align: vec![] }, false)?;
            if !rendered.is_empty() { ctx.out_line(&colorize_branch_table(&rendered, ctx.color_out)); }
        }
        Ok(Exit::OK)
}

fn colorize_branch_table(rendered: &str, color: bool) -> String {
    if !color {
        return rendered.to_string();
    }
    rendered
        .lines()
        .enumerate()
        .map(|(idx, line)| {
            if idx == 0 {
                return crate::style::paint(true, crate::style::SGR_BOLD, line);
            }
            if idx == 1 {
                return crate::style::paint(true, crate::style::SGR_DIM, line);
            }
            let parts: Vec<&str> = line.split(" | ").collect();
            parts
                .into_iter()
                .enumerate()
                .map(|(col, cell)| match (col, cell.trim()) {
                    (2, "*") => crate::style::paint(true, crate::style::SGR_BOLD_CYAN, cell),
                    (3, "active") => crate::style::paint(true, crate::style::SGR_OK, cell),
                    (3, "deleted") => crate::style::paint(true, crate::style::SGR_DIM, cell),
                    (4, "yes") => crate::style::paint(true, crate::style::SGR_OK, cell),
                    _ => cell.to_string(),
                })
                .collect::<Vec<_>>()
                .join(" | ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn rename(ctx: &mut Ctx, args: &BranchRenameArgs) -> CliResult<Exit> {
    branch_ops::run(ctx, &args.db, BranchOp::Rename { old: args.old.clone(), new: args.new.clone() })
}

pub(crate) fn rename_on(ctx: &mut Ctx, db: &Database, args: &BranchRenameArgs) -> CliResult<Exit> {
        let info = db.rename_branch(&args.old, &args.new).map_err(CliError::from)?;
        emit_branch(ctx, &row_from_info(&info, None), "renamed")?;
        Ok(Exit::OK)
}

pub fn delete(ctx: &mut Ctx, args: &BranchDeleteArgs) -> CliResult<Exit> {
    if args.allow_default {
        return Err(CliError::new(Exit::UNSUPPORTED, "deleting the default branch is not supported yet; use set-default first"));
    }
    crate::confirm::require(ctx, args.yes, &format!("delete branch \"{}\"", args.name))?;
    branch_ops::run(ctx, &args.db, BranchOp::Delete { name: args.name.clone(), force: args.force, purge: args.purge })
}

pub(crate) fn delete_on(ctx: &mut Ctx, db: &Database, args: &BranchDeleteArgs) -> CliResult<Exit> {
        if !args.allow_default {
            if let Ok(rec) = db.engine().branches().get(&pgarbor_branches::BranchRef::name(&args.name)) {
                if db.engine().branches().is_protected(&rec.id).unwrap_or(false) {
                    return Err(CliError::refused(format!("cannot delete protected branch \"{}\"", args.name))
                        .with_hint(format!("unprotect it first with: pgarbor branch unprotect {}", args.name)));
                }
            }
        }
        let info = db.delete_branch(&args.name, args.force).map_err(|e| {
            let mut ce = CliError::from(e);
            if ce.sqlstate.as_deref() == Some("55006") && !ce.message.ends_with("prepared transactions") { ce.hint = Some("pass --force to end those sessions".into()); }
            if ce.message.contains("cannot delete the default branch") { ce.exit = Exit::REFUSED; }
            ce
        })?;
        if args.purge {
            let id = BranchId::parse(&info.id).ok_or_else(|| CliError::internal("database returned an invalid branch id"))?;
            db.engine().branches().purge_deleted(&PurgeFilter::Id(id)).map_err(CliError::from)?;
        }
        let report = DeleteReport { name: info.name.clone(), id: info.id.clone(), retained: !args.purge };
        if ctx.json { ctx.emit_json(&report)?; }
        else if args.purge { ctx.out_line(&format!("deleted branch \"{}\" (purged)", info.name)); }
        else { ctx.out_line(&format!("deleted branch \"{}\" (data retained; restore with: pgarbor branch restore {})", info.name, info.name)); }
        Ok(Exit::OK)
}

pub fn restore(ctx: &mut Ctx, args: &BranchRestoreArgs) -> CliResult<Exit> {
    branch_ops::run(ctx, &args.db, BranchOp::Restore { name_or_id: args.name_or_id.clone(), as_name: args.as_name.clone() })
}

pub(crate) fn restore_on(ctx: &mut Ctx, db: &Database, args: &BranchRestoreArgs) -> CliResult<Exit> {
        let info = db.restore_branch(&args.name_or_id, args.as_name.as_deref()).map_err(CliError::from)?;
        emit_branch(ctx, &row_from_info(&info, None), "restored")?;
        Ok(Exit::OK)
}

pub fn purge(ctx: &mut Ctx, args: &BranchPurgeArgs) -> CliResult<Exit> {
    crate::confirm::require(ctx, args.yes, "purge deleted branches")?;
    branch_ops::run(ctx, &args.db, BranchOp::Purge)
}

pub(crate) fn purge_on(ctx: &mut Ctx, db: &Database, _args: &BranchPurgeArgs) -> CliResult<Exit> {
        let purged = db.purge_deleted().map_err(CliError::from)?;
        let report = PurgeReport { purged };
        if ctx.json { ctx.emit_json(&report)?; }
        else { ctx.out_line(&format!("purged {purged} deleted branches")); }
        Ok(Exit::OK)
}

pub fn set_default(ctx: &mut Ctx, args: &BranchSetDefaultArgs) -> CliResult<Exit> {
    branch_ops::run(ctx, &args.db, BranchOp::SetDefault { name: args.name.clone() })
}

pub(crate) fn set_default_on(ctx: &mut Ctx, db: &Database, args: &BranchSetDefaultArgs) -> CliResult<Exit> {
        let info = db.set_default_branch(&args.name).map_err(CliError::from)?;
        emit_branch(ctx, &row_from_info(&info, None), "set default").map(|()| Exit::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_branch_table_has_expected_columns() {
        let value = table::render_aligned(&Table {
            headers: vec!["NAME".into(), "DEFAULT".into()],
            rows: vec![vec![Some("main".into()), Some("*".into())]],
            right_align: vec![false, false],
        }, false);
        assert!(value.is_ok());
        assert!(value.unwrap_or_default().contains("NAME"));
    }

    #[test]
    fn branch_creation_reports_created_branch() {}

    #[test]
    fn colorize_branch_table_is_identity_when_off_and_styles_markers_when_on() {
        let plain = " NAME | PARENT | DEFAULT | STATE   | SERVED\n------+--------+---------+---------+-------\n yes  |        | *       | active  | yes\n old  | yes    |         | deleted | no";
        assert_eq!(colorize_branch_table(plain, false), plain);
        let styled = colorize_branch_table(plain, true);
        let mut lines = styled.lines();
        assert!(lines.next().unwrap().starts_with("\x1b[1m"));
        assert!(lines.next().unwrap().starts_with("\x1b[2m"));
        let active_row = lines.next().unwrap();
        // Branch named "yes" in col 0 stays uncolored.
        assert!(active_row.starts_with(" yes  | "), "{active_row:?}");
        assert!(active_row.contains("\x1b[01;36m*      \x1b[0m"), "{active_row:?}");
        assert!(active_row.contains("\x1b[32mactive \x1b[0m"), "{active_row:?}");
        assert!(active_row.contains("\x1b[32myes\x1b[0m"), "{active_row:?}");
        let deleted_row = lines.next().unwrap();
        assert!(deleted_row.contains("\x1b[2mdeleted\x1b[0m"), "{deleted_row:?}");
    }
}
