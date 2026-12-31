//! Relation footer printers for `\d` / `\d+` (indexes, sequences, constraints, policies,
//! extended statistics, and triggers), extracted from `shell_describe`.
use pgarbor::Session;

use crate::cmd::shell_describe_verbose;
use crate::ctx::{CliError, Ctx};

use super::{cell, quoted, rows, Relation};

pub(super) fn describe_index(ctx: &mut Ctx, session: &mut Session, relation: &Relation, plus: bool) -> Result<(), CliError> {
    let oid = &relation.oid;
    if relation.partition {
        let sql = format!("SELECT inhparent::pg_catalog.regclass::text FROM pg_catalog.pg_inherits WHERE inhrelid = {oid}::oid");
        for row in rows(ctx, session, &sql)? {
            ctx.out_line(&format!("Partition of: {} ", cell(&row, 0)));
        }
    }
    let sql = format!(
        "SELECT i.indisprimary::text, i.indisunique::text, am.amname, n.nspname || '.' || t.relname, \
         pg_catalog.pg_get_expr(i.indpred, i.indrelid, true), i.indisclustered::text, i.indisvalid::text, \
         COALESCE(con.condeferrable, false)::text, COALESCE(con.condeferred, false)::text, i.indnullsnotdistinct::text \
         FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid \
         JOIN pg_catalog.pg_am am ON am.oid = c.relam JOIN pg_catalog.pg_class t ON t.oid = i.indrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace \
         LEFT JOIN pg_catalog.pg_constraint con ON con.conrelid = i.indrelid AND con.conindid = i.indexrelid AND con.contype IN ('p', 'u', 'x') \
         WHERE i.indexrelid = {oid}::oid"
    );
    for row in rows(ctx, session, &sql)? {
        let on = |index: usize| cell(&row, index) == "true";
        let mut line = String::new();
        if on(0) {
            line.push_str("primary key, ");
        } else if on(1) {
            line.push_str(if on(9) { "unique nulls not distinct, " } else { "unique, " });
        }
        line.push_str(&format!("{}, for table \"{}\"", cell(&row, 2), cell(&row, 3)));
        if !cell(&row, 4).is_empty() { line.push_str(&format!(", predicate ({})", cell(&row, 4))); }
        if on(5) { line.push_str(", clustered"); }
        if !on(6) { line.push_str(", invalid"); }
        if on(7) { line.push_str(", deferrable"); }
        if on(8) { line.push_str(", initially deferred"); }
        ctx.out_line(&line);
    }
    if relation.kind == "I" {
        shell_describe_verbose::describe_children(ctx, session, oid, true, plus)?;
    }
    if plus {
        if relation.kind == "I" {
            shell_describe_verbose::access_method_footer(ctx, session, oid)?;
        }
        shell_describe_verbose::options_footer(ctx, session, oid)?;
    }
    Ok(())
}

pub(super) fn describe_sequence(ctx: &mut Ctx, session: &mut Session, oid: &str) -> Result<(), CliError> {
    let sql = format!(
        "SELECT pg_catalog.quote_ident(n.nspname) || '.' || pg_catalog.quote_ident(c.relname) || '.' || pg_catalog.quote_ident(a.attname), d.deptype::text \
         FROM pg_catalog.pg_depend d JOIN pg_catalog.pg_class c ON c.oid = d.refobjid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum = d.refobjsubid \
         WHERE d.classid = 'pg_catalog.pg_class'::pg_catalog.regclass AND d.refclassid = 'pg_catalog.pg_class'::pg_catalog.regclass \
         AND d.objid = {oid}::oid AND d.deptype IN ('a', 'i')"
    );
    for row in rows(ctx, session, &sql)? {
        let label = if cell(&row, 1) == "i" { "Sequence for identity column" } else { "Owned by" };
        ctx.out_line(&format!("{label}: {}", cell(&row, 0)));
    }
    Ok(())
}

/// The footer sections of a table description in psql's order, each printed only when it has entries.
pub(super) fn describe_sections(ctx: &mut Ctx, session: &mut Session, relation: &Relation, plus: bool) -> Result<(), CliError> {
    let oid = relation.oid.as_str();
    if relation.partition {
        let sql = format!(
            "SELECT i.inhparent::pg_catalog.regclass::text, pg_catalog.pg_get_expr(c.relpartbound, c.oid), i.inhdetachpending::text \
             FROM pg_catalog.pg_class c JOIN pg_catalog.pg_inherits i ON c.oid = i.inhrelid WHERE c.oid = {oid}::oid"
        );
        for row in rows(ctx, session, &sql)? {
            let detached = if cell(&row, 2) == "true" { " DETACH PENDING" } else { "" };
            ctx.out_line(&format!("Partition of: {} {}{detached}", cell(&row, 0), cell(&row, 1)));
            if plus { shell_describe_verbose::partition_constraint_footer(ctx, session, oid)?; }
        }
    }
    if relation.kind == "p" {
        for row in rows(ctx, session, &format!("SELECT pg_catalog.pg_get_partkeydef({oid}::oid)"))? {
            ctx.out_line(&format!("Partition key: {}", cell(&row, 0)));
        }
    }
    if relation.kind == "t" { shell_describe_verbose::toast_owner_footer(ctx, session, oid)?; }
    let indexes = format!(
        "SELECT c2.relname, CASE WHEN i.indisprimary THEN 'p' WHEN i.indisunique THEN 'u' ELSE '' END, \
         COALESCE(con.contype::text, ''), COALESCE(pg_catalog.pg_get_constraintdef(con.oid, true), ''), \
         pg_catalog.pg_get_indexdef(i.indexrelid, 0, true), COALESCE(con.condeferrable, false)::text, \
         COALESCE(con.condeferred, false)::text, i.indisclustered::text, i.indisvalid::text \
         FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c2 ON c2.oid = i.indexrelid \
         LEFT JOIN pg_catalog.pg_constraint con ON con.conrelid = i.indrelid AND con.conindid = i.indexrelid AND con.contype IN ('p', 'u', 'x') \
         WHERE i.indrelid = {oid}::oid ORDER BY i.indisprimary DESC, c2.relname"
    );
    let found = rows(ctx, session, &indexes)?;
    if !found.is_empty() {
        ctx.out_line("Indexes:");
    }
    for row in &found {
        let (flag, contype, definition) = (cell(row, 1), cell(row, 2), cell(row, 4));
        let mut line = format!("    {}", quoted(&cell(row, 0)));
        if contype == "x" {
            line.push_str(&format!(" {}", cell(row, 3)));
        } else {
            line.push_str(match (flag.as_str(), contype.as_str()) {
                ("p", _) => " PRIMARY KEY,",
                ("u", "u") => " UNIQUE CONSTRAINT,",
                ("u", _) => " UNIQUE,",
                _ => "",
            });
            let using = definition.find(" USING ").map_or(definition.as_str(), |at| &definition[at + " USING ".len()..]);
            line.push_str(&format!(" {using}"));
            if cell(row, 5) == "true" { line.push_str(" DEFERRABLE"); }
            if cell(row, 6) == "true" { line.push_str(" INITIALLY DEFERRED"); }
        }
        if cell(row, 7) == "true" { line.push_str(" CLUSTER"); }
        if cell(row, 8) != "true" { line.push_str(" INVALID"); }
        ctx.out_line(&line);
    }
    let checks = format!(
        "SELECT conname, pg_catalog.pg_get_constraintdef(oid, true) FROM pg_catalog.pg_constraint \
         WHERE conrelid = {oid}::oid AND contype = 'c' ORDER BY conname"
    );
    let found = rows(ctx, session, &checks)?;
    if !found.is_empty() {
        ctx.out_line("Check constraints:");
    }
    for row in &found {
        ctx.out_line(&format!("    {} {}", quoted(&cell(row, 0)), cell(row, 1)));
    }
    let foreign = format!(
        "SELECT conname, pg_catalog.pg_get_constraintdef(oid, true), conrelid::pg_catalog.regclass::text, \
         (conparentid <> 0)::text FROM pg_catalog.pg_constraint c WHERE conrelid = {oid}::oid AND contype = 'f' \
         AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint p WHERE p.oid = c.conparentid AND p.conrelid = c.conrelid) \
         ORDER BY conname"
    );
    let found = rows(ctx, session, &foreign)?;
    if !found.is_empty() {
        ctx.out_line("Foreign-key constraints:");
    }
    for row in &found {
        ctx.out_line(&format!("    {} {}", quoted(&cell(row, 0)), cell(row, 1)));
    }
    let referenced = format!(
        "SELECT conrelid::pg_catalog.regclass::text, conname, pg_catalog.pg_get_constraintdef(oid, true) \
         FROM pg_catalog.pg_constraint WHERE confrelid = {oid}::oid AND contype = 'f' AND conparentid = 0 ORDER BY conname"
    );
    let found = rows(ctx, session, &referenced)?;
    if !found.is_empty() {
        ctx.out_line("Referenced by:");
    }
    for row in &found {
        ctx.out_line(&format!("    TABLE {} CONSTRAINT {} {}", quoted(&cell(row, 0)), quoted(&cell(row, 1)), cell(row, 2)));
    }
    describe_policies(ctx, session, relation)?;
    describe_statistics(ctx, session, oid)?;
    if plus {
        shell_describe_verbose::footers_before_triggers(ctx, session, relation)?;
    }
    describe_triggers(ctx, session, oid)?;
    if relation.kind == "f" { shell_describe_verbose::foreign_table_footers(ctx, session, oid)?; }
    if relation.kind == "p" {
        shell_describe_verbose::describe_children(ctx, session, oid, true, plus)?;
    } else {
        let parents = format!(
            "SELECT inhparent::pg_catalog.regclass::text FROM pg_catalog.pg_inherits i \
             JOIN pg_catalog.pg_class c ON c.oid = i.inhrelid WHERE i.inhrelid = {oid}::oid AND NOT c.relispartition ORDER BY inhseqno"
        );
        let found = rows(ctx, session, &parents)?;
        for (i, row) in found.iter().enumerate() {
            let label = if i == 0 { "Inherits: " } else { "          " };
            let comma = if i + 1 < found.len() { "," } else { "" };
            ctx.out_line(&format!("{label}{}{comma}", cell(row, 0)));
        }
        shell_describe_verbose::describe_children(ctx, session, oid, false, plus)?;
    }
    if plus {
        shell_describe_verbose::footers_after_partitions(ctx, session, relation)?;
    }
    Ok(())
}

fn describe_policies(ctx: &mut Ctx, session: &mut Session, relation: &Relation) -> Result<(), CliError> {
    let sql = format!(
        "SELECT pol.polname, pol.polpermissive::text, CASE WHEN pol.polroles = '{{0}}' THEN NULL ELSE \
         pg_catalog.array_to_string(array(SELECT rolname FROM pg_catalog.pg_roles WHERE oid = ANY (pol.polroles) ORDER BY 1), ',') END, \
         pg_catalog.pg_get_expr(pol.polqual, pol.polrelid), pg_catalog.pg_get_expr(pol.polwithcheck, pol.polrelid), \
         CASE pol.polcmd WHEN 'r' THEN 'SELECT' WHEN 'a' THEN 'INSERT' WHEN 'w' THEN 'UPDATE' WHEN 'd' THEN 'DELETE' END \
         FROM pg_catalog.pg_policy pol WHERE pol.polrelid = {}::oid ORDER BY 1",
        relation.oid
    );
    let found = rows(ctx, session, &sql)?;
    let header = match (relation.row_security, relation.forced, found.is_empty()) {
        (true, false, false) => "Policies:",
        (true, true, false) => "Policies (forced row security enabled):",
        (true, false, true) => "Policies (row security enabled): (none)",
        (true, true, true) => "Policies (forced row security enabled): (none)",
        (false, _, false) => "Policies (row security disabled):",
        (false, _, true) => return Ok(()),
    };
    ctx.out_line(header);
    for row in &found {
        let mut line = format!("    POLICY {}", quoted(&cell(row, 0)));
        if cell(row, 1) != "true" { line.push_str(" AS RESTRICTIVE"); }
        if !cell(row, 5).is_empty() { line.push_str(&format!(" FOR {}", cell(row, 5))); }
        ctx.out_line(&line);
        if !cell(row, 2).is_empty() { ctx.out_line(&format!("      TO {}", cell(row, 2))); }
        if !cell(row, 3).is_empty() { ctx.out_line(&format!("      USING ({})", cell(row, 3))); }
        if !cell(row, 4).is_empty() { ctx.out_line(&format!("      WITH CHECK ({})", cell(row, 4))); }
    }
    Ok(())
}

fn describe_statistics(ctx: &mut Ctx, session: &mut Session, oid: &str) -> Result<(), CliError> {
    let sql = format!(
        "SELECT stxnamespace::pg_catalog.regnamespace::text, stxname, pg_catalog.pg_get_statisticsobjdef_columns(oid), \
         ('d' = ANY (stxkind))::text, ('f' = ANY (stxkind))::text, ('m' = ANY (stxkind))::text, stxrelid::pg_catalog.regclass::text \
         FROM pg_catalog.pg_statistic_ext WHERE stxrelid = {oid}::oid ORDER BY 1, 2"
    );
    let found = rows(ctx, session, &sql)?;
    if !found.is_empty() {
        ctx.out_line("Statistics objects:");
    }
    for row in &found {
        let kinds: Vec<&str> = [(3, "ndistinct"), (4, "dependencies"), (5, "mcv")]
            .iter()
            .filter(|(index, _)| cell(row, *index) == "true")
            .map(|(_, name)| *name)
            .collect();
        let kinds = if kinds.len() == 3 || kinds.is_empty() { String::new() } else { format!(" ({})", kinds.join(", ")) };
        ctx.out_line(&format!("    \"{}.{}\"{kinds} ON {} FROM {}", cell(row, 0), cell(row, 1), cell(row, 2), cell(row, 6)));
    }
    Ok(())
}

pub(super) fn describe_triggers(ctx: &mut Ctx, session: &mut Session, oid: &str) -> Result<(), CliError> {
    let sql = format!(
        "SELECT pg_catalog.pg_get_triggerdef(t.oid, true), t.tgenabled::text FROM pg_catalog.pg_trigger t \
         WHERE t.tgrelid = {oid}::oid AND NOT t.tgisinternal ORDER BY t.tgname"
    );
    let found = rows(ctx, session, &sql)?;
    for (state, header) in [("O", "Triggers:"), ("D", "Disabled user triggers:"), ("A", "Triggers firing always:"), ("R", "Triggers firing on replica only:")] {
        let listed: Vec<String> = found.iter().filter(|row| cell(row, 1) == state).map(|row| cell(row, 0)).collect();
        if !listed.is_empty() {
            ctx.out_line(header);
        }
        for definition in listed {
            let body = definition.split_once(" TRIGGER ").map_or(definition.as_str(), |(_, body)| body);
            ctx.out_line(&format!("    {body}"));
        }
    }
    Ok(())
}
