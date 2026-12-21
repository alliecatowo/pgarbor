//! `pg_trigger` and `pg_event_trigger`. The referential-integrity triggers PostgreSQL adds for foreign
//! keys are not listed: PGArbor enforces foreign keys without trigger objects.
use super::rowbuild::{d, RowBuilder};
use super::pg_class::keep_oid;
use super::{Row, ScanContext, ScanRequest, VirtualRelation};
use crate::builtin::relid;
use crate::model::Trigger;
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
        triggers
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
                    .set("tgqual", d::opt_text(t.when.as_ref().map(|w| w.sql.as_str())))
                    .set("tgoldtable", d::opt_text(t.old_table.as_deref()))
                    .set("tgnewtable", d::opt_text(t.new_table.as_deref()));
                row.finish()
            })
            .collect()
    }
}

struct PgEventTrigger;

impl VirtualRelation for PgEventTrigger {
    fn oid(&self) -> Oid {
        relid::PG_EVENT_TRIGGER
    }

    fn scan(&self, ctx: &ScanContext, _req: &ScanRequest) -> Result<Vec<Row>> {
        let schema = self.schema()?;
        let mut found = ctx.env.snapshot().event_triggers();
        found.sort_by_key(|t| t.oid);
        found
            .into_iter()
            .map(|t| {
                let mut row = RowBuilder::new(schema);
                row.set("oid", d::oid(t.oid))
                    .set("evtname", d::name(&t.name))
                    .set("evtevent", d::name(t.event.sql()))
                    .set("evtowner", d::oid(t.owner))
                    .set("evtfoid", d::oid(t.function))
                    .set("evtenabled", d::char_(t.enabled.as_char()))
                    .set("evttags", if t.tags.is_empty() { Datum::Null } else { d::text_array(&t.tags) });
                row.finish()
            })
            .collect()
    }
}

pub static RELATIONS: &[&dyn VirtualRelation] = &[&PgTrigger, &PgEventTrigger];
