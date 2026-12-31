//! Statement generation and savepoint-backed replay for branch apply.
use std::collections::{BTreeMap, HashMap};

use pgarbor_common::{PgError, Result};

use crate::session::Session;

use super::apply_inspect::{literal, paired_by_unique, read, scalar};
use super::{ApplyReport, Row, RowChange, Rows, Shape, Table, TableChanges};

/// INSERT rows together, so self-referencing foreign keys can see every inserted row.
fn insert_statement(t: &TableChanges, after: &[&Row]) -> String {
    let columns: Vec<_> = t.shape.columns.iter().zip(&t.shape.writable).filter_map(|(c, w)| w.then_some(c.as_str())).collect();
    if columns.is_empty() {
        return format!("INSERT INTO {} DEFAULT VALUES", t.table.sql);
    }
    let overriding = if t.shape.identity_always.contains(&true) { " OVERRIDING SYSTEM VALUE" } else { "" };
    let values: Vec<_> = after.iter().map(|row| {
        let values: Vec<_> = row.iter().zip(&t.shape.writable).filter(|&(_, w)| *w).map(|(v, _)| literal(v)).collect();
        format!("({})", values.join(", "))
    }).collect();
    format!("INSERT INTO {} ({}){overriding} VALUES {}", t.table.sql, columns.join(", "), values.join(", "))
}

/// The condition selecting the parent's row of a change by its primary key.
fn matching(shape: &Shape, change: &RowChange) -> String {
    let terms: Vec<String> = shape.key.iter().zip(&change.key_values)
        .filter_map(|(&i, v)| shape.columns.get(i).map(|c| format!("{c} = {}", literal(v)))).collect();
    terms.join(" AND ")
}

/// OR of the conditions, nested as a balanced tree so that many rows do not nest deeply.
fn any_of(conditions: &[String]) -> String {
    match conditions {
        [one] => format!("({one})"),
        _ => {
            let (left, right) = conditions.split_at(conditions.len() / 2);
            format!("({} OR {})", any_of(left), any_of(right))
        }
    }
}

/// `rows` split into the smallest groups that have to be inserted together: the cycles of the
/// table's references to itself (Tarjan's strongly connected components). A group comes after the
/// groups it refers to.
fn insert_groups<'a>(shape: &Shape, rows: &[&'a Row]) -> Vec<Vec<&'a Row>> {
    let values = |row: &'a Row, columns: &[usize]| -> Option<Vec<&'a str>> {
        columns.iter().map(|&i| row.get(i)?.as_deref()).collect()
    };
    let mut references = vec![Vec::new(); rows.len()];
    for (from, to) in &shape.self_references {
        let targets: HashMap<_, _> =
            rows.iter().enumerate().filter_map(|(i, row)| Some((values(row, to)?, i))).collect();
        for (i, row) in rows.iter().enumerate() {
            if let Some(&target) = values(row, from).and_then(|v| targets.get(&v)) {
                references[i].push(target);
            }
        }
    }
    // Iterative, since a chain of rows can be arbitrarily long.
    let mut index = vec![None; rows.len()];
    let mut low = vec![0; rows.len()];
    let mut open = vec![false; rows.len()];
    let (mut stack, mut groups, mut next) = (Vec::new(), Vec::new(), 0);
    for root in 0..rows.len() {
        let mut visit = vec![(root, 0)];
        while let Some((node, edge)) = visit.pop() {
            if edge == 0 {
                if index[node].is_some() {
                    continue;
                }
                index[node] = Some(next);
                low[node] = next;
                next += 1;
                stack.push(node);
                open[node] = true;
            }
            if let Some(&target) = references[node].get(edge) {
                visit.push((node, edge + 1));
                match index[target] {
                    None => visit.push((target, 0)),
                    Some(at) if open[target] => low[node] = low[node].min(at),
                    Some(_) => {}
                }
                continue;
            }
            if index[node] == Some(low[node]) {
                let mut group = Vec::new();
                while let Some(member) = stack.pop() {
                    open[member] = false;
                    group.push(rows[member]);
                    if member == node {
                        break;
                    }
                }
                group.reverse();
                groups.push(group);
            }
            if let Some(&(parent, _)) = visit.last() {
                low[parent] = low[parent].min(low[node]);
            }
        }
    }
    groups
}

/// Whether an UPDATE cannot carry `change`, as it gives an identity column a new value.
fn reassigns_identity(shape: &Shape, change: &RowChange) -> bool {
    let (Some(before), Some(after)) = (&change.before, &change.after) else { return false };
    shape.identity_always.iter().zip(before.iter().zip(after)).any(|(always, (old, new))| *always && old != new)
}

/// One UPDATE or DELETE carrying a change to the parent.
fn statement(t: &TableChanges, change: &RowChange) -> Result<String> {
    let columns = &t.shape.columns;
    let matching = || matching(&t.shape, change);
    match (&change.before, &change.after) {
        (_, None) => Ok(format!("DELETE FROM ONLY {} WHERE {}", t.table.sql, matching())),
        (None, Some(row)) => Ok(insert_statement(t, &[row])),
        (Some(before), Some(after)) => {
            let set: Vec<String> = columns.iter().zip(&t.shape.writable).zip(before.iter().zip(after))
                .filter(|((_, writable), (old, new))| **writable && old != new)
                .map(|((c, _), (_, new))| format!("{c} = {}", literal(new))).collect();
            if set.is_empty() {
                return Err(PgError::internal("branch row differs with no writable column changes"));
            }
            Ok(format!("UPDATE ONLY {} SET {} WHERE {}", t.table.sql, set.join(", "), matching()))
        }
    }
}

/// One statement of the replay, with what it takes to run it together with others.
struct Pending<'a> {
    sql: String,
    table: &'a TableChanges,
    /// The change of a row the parent already has; `None` for inserted rows.
    old: Option<&'a RowChange>,
    /// The rows of an INSERT that can still be split into `insert_groups`.
    rows: Vec<&'a Row>,
}

/// Run one statement under a savepoint. The inner error is an integrity constraint violation
/// (class 23), after which the transaction is as it was before the statement.
fn attempt(target: &mut Session, sql: &str) -> Result<std::result::Result<(), PgError>> {
    target.simple_query("SAVEPOINT pgarbor_apply")?;
    let outcome = match target.simple_query(sql) {
        Ok(_) => Ok(()),
        Err(e) if e.sqlstate.0.starts_with(b"23") => {
            target.simple_query("ROLLBACK TO SAVEPOINT pgarbor_apply")?;
            Err(e)
        }
        Err(e) => return Err(e),
    };
    target.simple_query("RELEASE SAVEPOINT pgarbor_apply")?;
    Ok(outcome)
}

/// A single statement reaching the final state of `pending`: it deletes the old row of every
/// delete and update, then inserts the updated and inserted rows, possibly into several tables. Constraints checked at the end of
/// a statement see only that state, as for rows referring to each other, and no unique value is
/// taken while another row still holds it, as when rows swapped values. The caller's comparison
/// of the parent's rows refuses any referential action the deletes may have fired.
fn replace_together(pending: &[Pending]) -> Option<String> {
    let mut old: BTreeMap<u32, (&TableChanges, Vec<String>)> = BTreeMap::new();
    let mut updated: BTreeMap<u32, (&TableChanges, Vec<&Row>)> = BTreeMap::new();
    let mut inserts = Vec::new();
    for p in pending {
        let Some(change) = p.old else {
            inserts.push(p.sql.clone());
            continue;
        };
        let oid = p.table.table.oid;
        old.entry(oid).or_insert_with(|| (p.table, Vec::new())).1.push(matching(&p.table.shape, change));
        if let Some(row) = &change.after {
            updated.entry(oid).or_insert_with(|| (p.table, Vec::new())).1.push(row);
        }
    }
    // A lone insert without deletes is the statement that already failed.
    if old.is_empty() && inserts.len() < 2 {
        return None;
    }
    inserts.extend(updated.values().map(|(t, rows)| insert_statement(t, rows)));
    let mut ctes: Vec<String> = old.values().enumerate().map(|(n, (t, rows))| {
        format!("d{n} AS (DELETE FROM ONLY {} WHERE {} RETURNING 1)", t.table.sql, any_of(rows))
    }).collect();
    // A data-modifying CTE runs when first read and the unread ones last, so reading every delete
    // in the main query puts all of them before the inserts.
    let counts: Vec<String> = (0..ctes.len()).map(|n| format!("(SELECT count(*) FROM d{n})")).collect();
    ctes.extend(inserts.iter().enumerate().map(|(n, sql)| format!("i{n} AS ({sql} RETURNING 1)")));
    let result = if counts.is_empty() { "1".to_owned() } else { counts.join(", ") };
    Some(format!("WITH {} SELECT {result}", ctes.join(", ")))
}

/// Run all row changes, deletes first. A statement that violates a constraint is retried after the
/// others, so that rows referring to each other can go in any order. When a whole pass makes no
/// progress, each table's INSERT is split into `insert_groups`, so that a row waiting for another
/// table does not hold back the rest; when nothing is left to split, the remaining changes run as
/// one statement; if that fails too, the error is reported.
/// Write the branch's changes to the parent and compare its rows with `expected`, adding a conflict
/// for each table that differs. Deletes run first, freeing the values that other changes take. A
/// delete's referential action can then remove or rewrite a row the branch had already moved away,
/// so if that order fails, the changes are replayed with the deletes held back until the other
/// changes are stuck, and then `release`d. If neither works, both orders are tried again with the
/// rows `paired_by_unique`, which turns changes of primary keys into updates.
pub(super) fn replay(
    target: &mut Session,
    changed: &[TableChanges],
    expected: &BTreeMap<u32, (Table, Shape, Rows)>,
    report: &mut ApplyReport,
) -> Result<()> {
    let run = |target: &mut Session, changed: &[TableChanges], deletes_last| -> Result<ApplyReport> {
        let mut outcome = report.clone();
        write(target, changed, &mut outcome, deletes_last)?;
        target.simple_query("SET CONSTRAINTS ALL IMMEDIATE")?;
        for (table, shape, rows) in expected.values() {
            if read(target, table, shape)? != *rows {
                outcome.conflicts.push(format!(
                    "applying the changes would also change other rows of table {} (a referential action, for example)",
                    table.name
                ));
            }
        }
        Ok(outcome)
    };
    target.simple_query("SAVEPOINT pgarbor_replay")?;
    let mut outcome = run(target, changed, false);
    let retry = match &outcome {
        Ok(first) => !first.conflicts.is_empty(),
        Err(e) => e.sqlstate.0.starts_with(b"23"),
    };
    if retry {
        let mut any_paired = false;
        let paired: Vec<TableChanges> = changed.iter().map(|t| {
            let changes = paired_by_unique(&t.shape, &t.changes);
            any_paired |= changes.is_some();
            TableChanges { changes: changes.unwrap_or_else(|| t.changes.clone()), ..t.clone() }
        }).collect();
        let mut attempts = vec![(changed, true)];
        if any_paired {
            attempts.extend([(paired.as_slice(), false), (paired.as_slice(), true)]);
        }
        for (changes, deletes_last) in attempts {
            target.simple_query("ROLLBACK TO SAVEPOINT pgarbor_replay")?;
            match run(target, changes, deletes_last) {
                Ok(next) if next.conflicts.is_empty() => {
                    outcome = Ok(next);
                    break;
                }
                // Nothing works: report what the first order found.
                Ok(_) => {}
                Err(e) if e.sqlstate.0.starts_with(b"23") => {}
                Err(e) => return Err(e),
            }
        }
    }
    *report = outcome?;
    Ok(())
}

fn write(target: &mut Session, changed: &[TableChanges], report: &mut ApplyReport, deletes_last: bool) -> Result<()> {
    let mut pending = Vec::new();
    // Deletes held back until nothing else makes progress.
    let mut held = Vec::new();
    let order: [fn(&RowChange) -> bool; 2] =
        [|c| c.after.is_none(), |c| c.before.is_some() && c.after.is_some()];
    for (pass, wanted) in order.iter().enumerate() {
        for t in changed {
            for change in t.changes.iter().filter(|c| wanted(c)) {
                let mut p = Pending { sql: String::new(), table: t, old: Some(change), rows: Vec::new() };
                p.sql = if reassigns_identity(&t.shape, change) {
                    // Delete and insert the row in one statement, keeping references to it valid.
                    replace_together(std::slice::from_ref(&p))
                        .ok_or_else(|| PgError::internal("changed row cannot be replaced"))?
                } else {
                    statement(t, change)?
                };
                if pass == 0 {
                    report.deleted += 1;
                    if deletes_last { held.push(p) } else { pending.push(p) }
                } else {
                    report.updated += 1;
                    pending.push(p);
                }
            }
        }
    }
    for t in changed {
        let inserted: Vec<_> = t.changes.iter().filter(|c| c.before.is_none()).filter_map(|c| c.after.as_ref()).collect();
        report.inserted += inserted.len() as u64;
        let insert = |sql| Pending { sql, table: t, old: None, rows: Vec::new() };
        if t.shape.writable.iter().any(|w| *w) {
            if !inserted.is_empty() {
                pending.push(Pending { sql: insert_statement(t, &inserted), table: t, old: None, rows: inserted });
            }
        } else {
            pending.extend(inserted.iter().map(|row| insert(insert_statement(t, &[*row]))));
        }
    }
    report.changes.extend(pending.iter().chain(&held).map(|p| p.sql.clone()));
    while !pending.is_empty() || !held.is_empty() {
        if pending.is_empty() {
            release(target, &mut held, &mut pending)?;
            continue;
        }
        let before = pending.len();
        let mut failed = Vec::new();
        let mut first_error = None;
        for p in pending {
            if let Err(e) = attempt(target, &p.sql)? {
                first_error.get_or_insert(e);
                failed.push(p);
            }
        }
        if failed.len() < before {
            pending = failed;
            continue;
        }
        let mut split = false;
        pending = Vec::new();
        for p in failed {
            let groups = if p.rows.is_empty() { Vec::new() } else { insert_groups(&p.table.shape, &p.rows) };
            if groups.len() > 1 {
                split = true;
                let table = p.table;
                pending.extend(groups.into_iter().map(|rows| Pending {
                    sql: insert_statement(table, &rows),
                    table,
                    old: None,
                    rows: Vec::new(),
                }));
            } else {
                pending.push(p);
            }
        }
        if !split {
            if !held.is_empty() {
                release(target, &mut held, &mut pending)?;
                continue;
            }
            let together = match replace_together(&pending) {
                Some(sql) => attempt(target, &sql)?.is_ok(),
                None => false,
            };
            if !together {
                return Err(first_error.unwrap_or_else(|| PgError::internal("no row change could be applied")));
            }
            break;
        }
    }
    Ok(())
}

/// Let some of the `held` deletes run, as the `pending` statements are stuck or done. Only deletes
/// whose referential actions leave every row still to be updated as it is run here: what they free
/// can be enough for that row to move away before the other deletes run. They run as one statement
/// if possible, so that no referential action can rewrite the key of a row another of them has yet
/// to delete, and one by one otherwise. Without such a delete, all of the held ones join `pending`.
fn release<'a>(target: &mut Session, held: &mut Vec<Pending<'a>>, pending: &mut Vec<Pending<'a>>) -> Result<()> {
    let mut waiting: BTreeMap<u32, (&TableChanges, Vec<String>)> = BTreeMap::new();
    for p in pending.iter() {
        if let Some(change) = p.old.filter(|c| c.after.is_some()) {
            let rows = waiting.entry(p.table.table.oid).or_insert_with(|| (p.table, Vec::new()));
            rows.1.push(matching(&p.table.shape, change));
        }
    }
    // What the waiting rows hold now. A delete that changes any of it has removed or rewritten one.
    let mut unmoved = Vec::new();
    for (t, rows) in waiting.values() {
        let read = format!(
            "SELECT coalesce(string_agg(ROW(pgarbor_row.*)::text, ',' ORDER BY ROW(pgarbor_row.*)::text), '') \
             FROM ONLY {} AS pgarbor_row WHERE {}",
            t.table.sql, any_of(rows)
        );
        let held_values = scalar(target, &read)?;
        unmoved.push((read, held_values));
    }
    // Run `sql`, and undo it unless it succeeds and leaves the waiting rows alone.
    let run_safely = |target: &mut Session, sql: &str| -> Result<bool> {
        target.simple_query("SAVEPOINT pgarbor_release")?;
        let mut safe = attempt(target, sql)?.is_ok();
        for (read, values) in &unmoved {
            safe = safe && scalar(target, read)? == *values;
        }
        if !safe {
            target.simple_query("ROLLBACK TO SAVEPOINT pgarbor_release")?;
        }
        target.simple_query("RELEASE SAVEPOINT pgarbor_release")?;
        Ok(safe)
    };
    if let Some(together) = replace_together(held)
        && run_safely(target, &together)? {
            held.clear();
            return Ok(());
        }
    let before = held.len();
    let mut kept = Vec::new();
    for delete in std::mem::take(held) {
        if !run_safely(target, &delete.sql)? {
            kept.push(delete);
        }
    }
    if kept.len() == before {
        pending.append(&mut kept);
    }
    *held = kept;
    Ok(())
}
