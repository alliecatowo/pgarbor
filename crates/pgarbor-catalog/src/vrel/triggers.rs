//! `pg_trigger`. PGArbor enforces foreign keys without trigger objects; the rows PostgreSQL has for
//! them, and for deferrable unique constraints, are made from the `pg_constraint` rows.
use crate::vrel::rowbuild::opt_expr;
use crate::printer::TextOwner;
use super::rowbuild::{d, RowBuilder};
use super::pg_class::keep_oid;
use super::{Row, ScanContext, ScanRequest, VirtualRelation};
use crate::builtin::{relid, SystemRel};
use crate::model::{Constraint, ConstraintKind, FkAction, Trigger};
use pgarbor_common::{Oid, Result};
use pgarbor_types::Datum;

struct PgTrigger;

/// `tgargs`: every argument followed by a NUL byte.
fn args_bytes(t: &Trigger) -> Vec<u8> {
    t.args.iter().flat_map(|a| a.bytes().chain(std::iter::once(0))).collect()
}

impl VirtualRelation for PgTrigger {
    fn oid(&self) -> Oid {
        relid::PG_TRIGGER
    }

    fn scan(&self, ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
        let schema = self.schema()?;
        let triggers = &ctx.env.snapshot().data().triggers;
        let mut rows = ri_rows(ctx, req, schema)?;
        let own = triggers
            .values()
            .filter(|t| keep_oid(req, 0, t.oid) && keep_oid(req, 1, t.relation))
            .map(|t| {
                let mut row = RowBuilder::new(schema);
                row.set("oid", d::oid(t.oid))
                    .set("tgrelid", d::oid(t.relation))
                    .set("tgparentid", d::oid(t.parent))
                    .set("tgname", d::name(&t.name))
                    .set("tgfoid", d::oid(t.function))
                    .set("tgtype", d::int2(t.type_bits()))
                    .set("tgenabled", d::char_(t.enabled.as_char()))
                    .set("tgisinternal", d::bool_(false))
                    .set("tgconstrrelid", d::oid(t.constraint_relation))
                    .set("tgconstrindid", d::oid(0))
                    .set("tgconstraint", d::oid(t.constraint))
                    .set("tgdeferrable", d::bool_(t.deferrable))
                    .set("tginitdeferred", d::bool_(t.initially_deferred))
                    .set("tgnargs", d::int2(t.args.len() as i16))
                    .set("tgattr", d::int2vector(&t.columns))
                    .set("tgargs", Datum::Bytea(args_bytes(t)))
                    .set("tgqual", opt_expr(ctx.env, TextOwner::Trigger(t.relation), t.when.as_ref()))
                    .set("tgoldtable", d::opt_text(t.old_table.as_deref()))
                    .set("tgnewtable", d::opt_text(t.new_table.as_deref()));
                row.finish()
            })
            .collect::<Result<Vec<Row>>>()?;
        rows.extend(own);
        Ok(rows)
    }
}

/// The triggers PostgreSQL enforces foreign keys with (`createForeignKeyActionTriggers`,
/// `createForeignKeyCheckTriggers`).
fn ri_rows(ctx: &ScanContext, req: &ScanRequest, schema: &'static SystemRel) -> Result<Vec<Row>> {
    let snap = ctx.env.snapshot();
    let mut keys: Vec<&Constraint> =
        snap.data().constraints.values().filter(|c| c.kind == ConstraintKind::ForeignKey).collect();
    keys.sort_by_key(|c| c.oid);
    let mut out = Vec::new();
    for c in keys {
        let Some(fk) = c.fk.as_ref() else { continue };
        for nth in c.ri_triggers() {
            let oid = c.trigger_oid(nth);
            // 0 and 1 act on the referenced table for DELETE and UPDATE; 2 and 3 check INSERT and UPDATE.
            let check = nth >= 2;
            let relation = if check { c.table } else { fk.ref_table };
            if !(keep_oid(req, 0, oid) && keep_oid(req, 1, relation)) {
                continue;
            }
            let action = if nth == 0 { fk.on_delete } else { fk.on_update };
            let update = nth % 2 == 1;
            let function: Oid = if check {
                1644
            } else {
                match action {
                    FkAction::Cascade => 1646,
                    FkAction::Restrict => 1648,
                    FkAction::SetNull => 1650,
                    FkAction::SetDefault => 1652,
                    FkAction::NoAction => 1654,
                }
            } + Oid::from(update);
            // ROW (1), AFTER, and INSERT (4), DELETE (8) or UPDATE (16).
            let type_bits: i16 = 1 | if update { 16 } else if check { 4 } else { 8 };
            // Only checking may wait for the end of the transaction, not acting.
            let waits = check || action == FkAction::NoAction;
            let parent = snap.constraint(c.parent).filter(|p| p.ri_triggers().contains(&nth));
            let enabled = if check { fk.check_triggers } else { fk.action_triggers };
            let mut row = RowBuilder::new(schema);
            row.set("oid", d::oid(oid))
                .set("tgrelid", d::oid(relation))
                .set("tgparentid", d::oid(parent.map_or(0, |p| p.trigger_oid(nth))))
                .set("tgname", d::name(&c.trigger_name(nth)))
                .set("tgfoid", d::oid(function))
                .set("tgtype", d::int2(type_bits))
                .set("tgenabled", d::char_(enabled.as_char()))
                .set("tgisinternal", d::bool_(true))
                .set("tgconstrrelid", d::oid(if check { fk.ref_table } else { c.table }))
                .set("tgconstrindid", d::oid(c.index))
                .set("tgconstraint", d::oid(c.oid))
                .set("tgdeferrable", d::bool_(waits && c.deferrable))
                .set("tginitdeferred", d::bool_(waits && c.initially_deferred))
                .set("tgnargs", d::int2(0))
                .set("tgattr", d::int2vector(&[]))
                .set("tgargs", Datum::Bytea(Vec::new()));
            out.push(row.finish()?);
        }
    }
    let deferrable = |c: &&Constraint| {
        matches!(c.kind, ConstraintKind::PrimaryKey | ConstraintKind::Unique | ConstraintKind::Exclusion) && c.deferrable
    };
    for c in snap.data().constraints.values().filter(deferrable) {
        let oid = c.trigger_oid(0);
        if !(keep_oid(req, 0, oid) && keep_oid(req, 1, c.table)) {
            continue;
        }
        // PG gives the trigger of a partition no `tgparentid`. `unique_key_recheck`, AFTER INSERT OR UPDATE FOR EACH ROW.
        let mut row = RowBuilder::new(schema);
        row.set("oid", d::oid(oid))
            .set("tgrelid", d::oid(c.table))
            .set("tgparentid", d::oid(0))
            .set("tgname", d::name(&c.trigger_name(0)))
            .set("tgfoid", d::oid(1250))
            .set("tgtype", d::int2(1 | 4 | 16))
            .set("tgenabled", d::char_(b'O'))
            .set("tgisinternal", d::bool_(true))
            .set("tgconstrrelid", d::oid(0))
            .set("tgconstrindid", d::oid(c.index))
            .set("tgconstraint", d::oid(c.oid))
            .set("tgdeferrable", d::bool_(true))
            .set("tginitdeferred", d::bool_(c.initially_deferred))
            .set("tgnargs", d::int2(0))
            .set("tgattr", d::int2vector(&[]))
            .set("tgargs", Datum::Bytea(Vec::new()));
        out.push(row.finish()?);
    }
    Ok(out)
}

pub static RELATIONS: &[&dyn VirtualRelation] = &[&PgTrigger];
