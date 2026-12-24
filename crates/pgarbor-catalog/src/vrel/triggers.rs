//! `pg_trigger`. PGArbor enforces foreign keys without trigger objects; the rows PostgreSQL has for
//! them, and for deferrable unique constraints, are made from the `pg_constraint` rows.
use crate::vrel::rowbuild::opt_expr;
use crate::printer::TextOwner;
use super::rowbuild::{d, RowBuilder};
use super::pg_class::keep_oid;
use super::{Row, ScanContext, ScanRequest, VirtualRelation};
use crate::builtin::relid;
use crate::model::{Constraint, Trigger};
use std::borrow::Cow;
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
        let snap = ctx.env.snapshot();
        let mut constraints: Vec<&Constraint> = snap.data().constraints.values().collect();
        constraints.sort_by_key(|c| c.oid);
        let own = snap.data().triggers.values().map(|t| (Cow::Borrowed(t), false, 0));
        let internal = constraints.into_iter().flat_map(|c| {
            crate::ri_rows::internal_triggers(snap, c).into_iter().map(|t| (Cow::Owned(t), true, c.index))
        });
        own.chain(internal)
            .filter(|(t, _, _)| keep_oid(req, 0, t.oid) && keep_oid(req, 1, t.relation))
            .map(|(t, internal, index)| {
                let mut row = RowBuilder::new(schema);
                row.set("oid", d::oid(t.oid))
                    .set("tgrelid", d::oid(t.relation))
                    .set("tgparentid", d::oid(t.parent))
                    .set("tgname", d::name(&t.name))
                    .set("tgfoid", d::oid(t.function))
                    .set("tgtype", d::int2(t.type_bits()))
                    .set("tgenabled", d::char_(t.enabled.as_char()))
                    .set("tgisinternal", d::bool_(internal))
                    .set("tgconstrrelid", d::oid(t.constraint_relation))
                    .set("tgconstrindid", d::oid(index))
                    .set("tgconstraint", d::oid(t.constraint))
                    .set("tgdeferrable", d::bool_(t.deferrable))
                    .set("tginitdeferred", d::bool_(t.initially_deferred))
                    .set("tgnargs", d::int2(t.args.len() as i16))
                    .set("tgattr", d::int2vector(&t.columns))
                    .set("tgargs", Datum::Bytea(args_bytes(&t)))
                    .set("tgqual", opt_expr(ctx.env, TextOwner::Trigger(t.relation), t.when.as_ref()))
                    .set("tgoldtable", d::opt_text(t.old_table.as_deref()))
                    .set("tgnewtable", d::opt_text(t.new_table.as_deref()));
                row.finish()
            })
            .collect()
    }
}

pub static RELATIONS: &[&dyn VirtualRelation] = &[&PgTrigger];
