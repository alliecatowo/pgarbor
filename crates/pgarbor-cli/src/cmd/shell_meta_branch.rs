//! `\branch` meta-command and `\branch undo` for the shell.
use pgarbor::Session;

use crate::cmd::shell_echo;
use crate::ctx::{CliError, Ctx};

use super::{interpolate, switch_branch, write_diagnostic, MetaOutcome, ShellSettings};

/// `\branch [list|tree|create|switch|delete|diff|undo ...]` inside `pgarbor shell`.
pub(super) fn run_branch_meta(
    ctx: &mut Ctx,
    session: &mut Session,
    settings: &mut ShellSettings,
    arg: &str,
) -> Result<MetaOutcome, CliError> {
    let words = shell_echo::words(&interpolate(arg, &settings.variables));
    let current = session.branch_name().to_owned();
    let Some((sub, rest)) = words.split_first() else {
        ctx.out_line(&format!("Branch: {current}"));
        return Ok(MetaOutcome::Continue);
    };
    match sub.as_str() {
        "list" => {
            let branches = session.database().list_branches(true).map_err(CliError::from)?;
            ctx.out_line("Name | Parent | Head | Default | Current");
            for item in branches {
                let name = if item.deleted {
                    format!("{} [deleted]", item.name)
                } else {
                    item.name.clone()
                };
                let is_current = !item.deleted && item.name == current;
                let marker = if is_current { "*" } else { "" };
                ctx.out_line(&format!(
                    "{name} | {} | {} | {} | {marker}",
                    item.parent.as_deref().unwrap_or(""),
                    item.head_seq,
                    item.is_default,
                ));
            }
            Ok(MetaOutcome::Continue)
        }
        "tree" => {
            use crate::cmd::branch::tree;
            let branches = session.database().list_branches(true).map_err(CliError::from)?;
            let nodes: Vec<tree::Node> = branches
                .into_iter()
                .map(|b| {
                    let mut marks = Vec::new();
                    if b.is_default { marks.push("*"); }
                    if !b.deleted && b.name == current { marks.push("[current]"); }
                    if b.deleted { marks.push("[deleted]"); }
                    tree::Node {
                        name: b.name,
                        parent: b.parent,
                        marks: marks.join(" "),
                    }
                })
                .collect();
            let glyphs = tree::glyphs_for(ctx.terminal, tree::locale_from_env().as_deref());
            let rendered = tree::render_styled(&nodes, glyphs, ctx.color_out);
            if !rendered.is_empty() {
                ctx.out_line(&rendered);
            }
            Ok(MetaOutcome::Continue)
        }
        "create" => {
            let (name, from) = match rest {
                [name] => (name.as_str(), current.as_str()),
                [name, from] => (name.as_str(), from.as_str()),
                _ => {
                    write_diagnostic(ctx, "usage: \\branch create NAME [FROM]");
                    return Ok(MetaOutcome::Continue);
                }
            };
            match session.database().create_branch(name, from) {
                Ok(info) => {
                    ctx.out_line(&format!(
                        "Created branch \"{}\" from \"{from}\" (id {}).",
                        info.name, info.id
                    ));
                }
                Err(error) => {
                    CliError::from(error).render(ctx);
                    ctx.failed = true;
                }
            }
            Ok(MetaOutcome::Continue)
        }
        "switch" => {
            let [name] = rest else {
                write_diagnostic(ctx, "usage: \\branch switch NAME");
                return Ok(MetaOutcome::Continue);
            };
            switch_branch(ctx, session, settings, name)
        }
        "delete" => {
            let [name] = rest else {
                write_diagnostic(ctx, "usage: \\branch delete NAME");
                return Ok(MetaOutcome::Continue);
            };
            if name == &current {
                write_diagnostic(
                    ctx,
                    "cannot delete the current branch; switch to another branch first",
                );
                return Ok(MetaOutcome::Continue);
            }
            let branches = session.database().list_branches(false).map_err(CliError::from)?;
            let Some(info) = branches.iter().find(|b| b.name == *name) else {
                write_diagnostic(ctx, &format!("branch \"{name}\" does not exist"));
                return Ok(MetaOutcome::Continue);
            };
            if info.is_default {
                write_diagnostic(
                    ctx,
                    "cannot delete the default branch; change the default branch first",
                );
                return Ok(MetaOutcome::Continue);
            }
            if let Some(id) = pgarbor_common::BranchId::parse(&info.id)
                && session.database().engine().branches().is_protected(&id).unwrap_or(false) {
                    write_diagnostic(
                        ctx,
                        &format!(
                            "cannot delete protected branch \"{name}\" (run: pgarbor branch unprotect {name})"
                        ),
                    );
                    return Ok(MetaOutcome::Continue);
                }
            match session.database().delete_branch(name, false) {
                Ok(_) => {
                    ctx.out_line(&format!(
                        "Deleted branch \"{name}\" (data retained; restore with: pgarbor branch restore {name})."
                    ));
                }
                Err(error) => {
                    CliError::from(error).render(ctx);
                    ctx.failed = true;
                }
            }
            Ok(MetaOutcome::Continue)
        }
        "diff" => {
            let (base, label) = match rest {
                [] => (pgarbor::DiffBase::ForkPoint, "the fork point".to_string()),
                [against] => (
                    pgarbor::DiffBase::Branch(pgarbor_branches::BranchRef::name(against.clone())),
                    format!("branch \"{against}\""),
                ),
                _ => {
                    write_diagnostic(ctx, "usage: \\branch diff [AGAINST]");
                    return Ok(MetaOutcome::Continue);
                }
            };
            match session.database().diff_branch(&current, &base) {
                Ok(diff) => {
                    ctx.out_line(&format!(
                        "schema of \"{}\" (commit {}) compared with {label} (commit {})",
                        diff.branch, diff.head_seq, diff.base_seq
                    ));
                    if diff.schema.is_empty() {
                        ctx.out_line("no schema changes");
                    } else {
                        for line in pgarbor::render_diff(&diff.schema).lines() {
                            ctx.out_line(&crate::style::diff_line(ctx.color_out, line));
                        }
                    }
                }
                Err(error) => {
                    let no_fork = base == pgarbor::DiffBase::ForkPoint
                        && error.sqlstate == pgarbor::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE;
                    let mut cli = CliError::from(error);
                    if no_fork {
                        cli.hint = Some("pass a branch name: \\branch diff AGAINST".to_string());
                    }
                    cli.render(ctx);
                    ctx.failed = true;
                }
            }
            Ok(MetaOutcome::Continue)
        }
        "undo" => run_branch_undo(ctx, session, settings, &current, rest),
        other => {
            write_diagnostic(
                ctx,
                &format!(
                    "unknown \\branch subcommand \"{other}\"; expected list, tree, create, switch, delete, diff or undo"
                ),
            );
            Ok(MetaOutcome::Continue)
        }
    }
}

fn run_branch_undo(
    ctx: &mut Ctx,
    session: &mut Session,
    settings: &mut ShellSettings,
    current: &str,
    rest: &[String],
) -> Result<MetaOutcome, CliError> {
    let branches = session.database().list_branches(false).map_err(CliError::from)?;
    let current_info = branches.iter().find(|b| b.name == current);
    let undo_prefix = format!("{current}-undo-");
    let undo_branches: Vec<String> = branches
        .iter()
        .filter(|b| b.name.starts_with(&undo_prefix))
        .map(|b| b.name.clone())
        .collect();
    let snapshots = current_info.map(|b| b.snapshots.clone()).unwrap_or_default();

    let Some(target) = rest.first() else {
        if snapshots.is_empty() && undo_branches.is_empty() {
            ctx.out_line(&format!("No snapshots or undo branches found for \"{current}\"."));
            ctx.out_line(&format!(
                "Hint: save a snapshot with: pgarbor branch snapshot create {current} <label>"
            ));
            ctx.out_line(&format!(
                "Hint: to rewind to the fork point: pgarbor branch reset {current} --to-fork --yes"
            ));
            return Ok(MetaOutcome::Continue);
        }
        if let Some(latest_snap) = snapshots.last() {
            ctx.out_line(&format!("Latest snapshot on \"{current}\": \"{latest_snap}\""));
            ctx.out_line(&format!(
                "Hint: run \\branch undo {latest_snap} or: pgarbor branch reset {current} --to-snapshot {latest_snap} --yes"
            ));
        }
        if let Some(latest_undo) = undo_branches.last() {
            ctx.out_line(&format!("Latest undo branch for \"{current}\": \"{latest_undo}\""));
            ctx.out_line(&format!("Hint: run \\branch undo {latest_undo} (switches without discarding changes)"));
        }
        return Ok(MetaOutcome::Continue);
    };
    if rest.len() > 1 {
        write_diagnostic(ctx, "usage: \\branch undo [SNAPSHOT_OR_BRANCH]");
        return Ok(MetaOutcome::Continue);
    }
    // Switching to an existing undo branch (or any other active branch) is non-destructive.
    if branches.iter().any(|b| b.name == *target) {
        return switch_branch(ctx, session, settings, target);
    }
    if !snapshots.iter().any(|s| s == target) {
        write_diagnostic(
            ctx,
            &format!("no snapshot or undo branch \"{target}\" found for \"{current}\""),
        );
        if let Some(latest_snap) = snapshots.last() {
            ctx.out_line(&format!("Hint: latest snapshot is \"{latest_snap}\""));
        }
        if let Some(latest_undo) = undo_branches.last() {
            ctx.out_line(&format!("Hint: latest undo branch is \"{latest_undo}\""));
        }
        return Ok(MetaOutcome::Continue);
    }
    if let Some(id) = current_info.and_then(|b| pgarbor_common::BranchId::parse(&b.id))
        && session.database().engine().branches().is_protected(&id).unwrap_or(false) {
            write_diagnostic(
                ctx,
                &format!(
                    "cannot rewind protected branch \"{current}\" (run: pgarbor branch unprotect {current})"
                ),
            );
            return Ok(MetaOutcome::Continue);
        }
    let Some(parking_branch) = branches
        .iter()
        .find(|b| b.name != current)
        .map(|b| b.name.clone())
    else {
        write_diagnostic(
            ctx,
            &format!(
                "cannot rewind the only active branch \"{current}\" while this session holds it open"
            ),
        );
        ctx.out_line(&format!(
            "Hint: pgarbor branch reset {current} --to-snapshot {target} --yes"
        ));
        return Ok(MetaOutcome::Continue);
    };
    let db = session.database().clone();
    let session_opts = pgarbor::SessionOptions {
        user: session.user_name().to_owned(),
        database: session.database_name().to_owned(),
        application_name: "pgarbor shell".to_owned(),
        ..pgarbor::SessionOptions::default()
    };
    let parking = match db.session(&parking_branch, session_opts.clone()) {
        Ok(s) => s,
        Err(error) => {
            CliError::from(error).render(ctx);
            ctx.failed = true;
            return Ok(MetaOutcome::Continue);
        }
    };
    let old = std::mem::replace(session, parking);
    old.close();
    let recovery = format!("{current}-before-undo-{}", crate::humanize::now_unix_ms());
    let reset_res = db.reset_branch_with_recovery(
        current,
        pgarbor_branches::ResetTarget::Snapshot(target.clone()),
        Some(&recovery),
        false,
    );
    match db.session(current, session_opts) {
        Ok(restored) => {
            let park = std::mem::replace(session, restored);
            park.close();
        }
        Err(error) => {
            settings.disconnected = true;
            CliError::from(error).render(ctx);
            ctx.failed = true;
            return Ok(MetaOutcome::Continue);
        }
    }
    match reset_res {
        Ok(info) => {
            ctx.out_line(&format!(
                "Rewound branch \"{current}\" to snapshot \"{target}\" (head commit {}, recovery snapshot \"{recovery}\").",
                info.head_seq
            ));
        }
        Err(error) => {
            CliError::from(error).render(ctx);
            ctx.failed = true;
        }
    }
    Ok(MetaOutcome::Continue)
}
