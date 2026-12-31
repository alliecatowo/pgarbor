//! Metadata, role, composite-type, trigger, and sequence `information_schema` producers extracted from `is_core`.
use super::*;
use crate::printer::TextOwner;

impl<'a> Session<'a> {
    /// `information_schema_catalog_name`: one row.
    pub(super) fn catalog_name(&self, s: &'static SystemRel) -> Result<Vec<Row>> {
        let mut b = RowBuilder::new(s);
        b.set("catalog_name", d::text(&self.db_name));
        Ok(vec![b.finish()?])
    }

    /// `character_sets`: one row describing the database encoding.
    pub(super) fn character_sets(&self, s: &'static SystemRel) -> Result<Vec<Row>> {
        let (collate_schema, collate_name) = match self.db_default_collation() {
            Some(c) => (Some(self.ns_name(c.namespace)?), Some(c.name)),
            None => (None, None),
        };
        let encoding = crate::ext::encoding_name(self.env.database_encoding());
        let mut b = RowBuilder::new(s);
        b.set("character_set_catalog", Datum::Null)
            .set("character_set_schema", Datum::Null)
            .set("character_set_name", d::text(encoding))
            .set("character_repertoire", d::text(if encoding == "UTF8" { "UCS" } else { encoding }))
            .set("form_of_use", d::text(encoding))
            .set("default_collate_catalog", d::text(&self.db_name))
            .set("default_collate_schema", d::opt_text(collate_schema))
            .set("default_collate_name", d::opt_text(collate_name.as_deref()));
        Ok(vec![b.finish()?])
    }

    /// `collations`: every usable builtin collation (no privilege filter in PG).
    pub(super) fn collations(&self, s: &'static SystemRel) -> Result<Vec<Row>> {
        let mut rows = Vec::new();
        for c in self.usable_collations() {
            let mut b = RowBuilder::new(s);
            b.set("collation_catalog", d::text(&self.db_name))
                .set("collation_schema", d::text(self.ns_name(c.namespace)?))
                .set("collation_name", d::text(&c.name))
                .set("pad_attribute", d::text("NO PAD"));
            rows.push(b.finish()?);
        }
        Ok(rows)
    }

    /// `collation_character_set_applicability`: one row per usable builtin collation.
    pub(super) fn collation_applicability(&self, s: &'static SystemRel) -> Result<Vec<Row>> {
        let mut rows = Vec::new();
        for c in self.usable_collations() {
            let mut b = RowBuilder::new(s);
            b.set("collation_catalog", d::text(&self.db_name))
                .set("collation_schema", d::text(self.ns_name(c.namespace)?))
                .set("collation_name", d::text(&c.name))
                .set("character_set_catalog", Datum::Null)
                .set("character_set_schema", Datum::Null)
                .set("character_set_name", d::text(crate::ext::encoding_name(self.env.database_encoding())));
            rows.push(b.finish()?);
        }
        Ok(rows)
    }

    /// `enabled_roles`: every role the current user has the privileges of (all roles for a
    /// superuser), sorted by OID.
    pub(super) fn enabled_roles(&self, s: &'static SystemRel) -> Result<Vec<Row>> {
        let mut roles: Vec<(Oid, &str)> =
            self.snap.indexes().roles.values().map(|r| (r.oid, r.name.as_str())).collect();
        roles.sort_by_key(|(oid, _)| *oid);
        let mut rows = Vec::new();
        for (oid, name) in roles {
            if self.graph.has_privs_of_role(self.user, oid)? {
                let mut b = RowBuilder::new(s);
                b.set("role_name", d::text(name));
                rows.push(b.finish()?);
            }
        }
        Ok(rows)
    }

    /// `(member, roleid, admin_option)` edges of `pg_auth_members` plus the implicit
    /// `pg_database_owner` membership of the database owner (PG UNION in `applicable_roles`).
    fn membership_edges(&self) -> Result<BTreeSet<(Oid, Oid, bool)>> {
        let mut edges = BTreeSet::new();
        for m in crate::ddl::role::memberships(self.snap.data()) {
            edges.insert((m.member, m.role, m.admin_option));
        }
        edges.insert((self.db_owner, PG_DATABASE_OWNER, false));
        Ok(edges)
    }

    /// Shared body of `applicable_roles` (all edges) and `administrable_role_authorizations`
    /// (`admin_only`: edges with the admin option).
    pub(super) fn applicable_roles(&self, s: &'static SystemRel, admin_only: bool) -> Result<Vec<Row>> {
        let mut rows = Vec::new();
        for (member, roleid, admin) in self.membership_edges()? {
            if admin_only && !admin {
                continue;
            }
            let (Some(grantee), Some(role_name)) = (self.role_name(member), self.role_name(roleid)) else {
                continue;
            };
            if !self.graph.has_privs_of_role(self.user, member)? {
                continue;
            }
            let mut b = RowBuilder::new(s);
            b.set("grantee", d::text(grantee))
                .set("role_name", d::text(role_name))
                .set("is_grantable", yes_no(admin));
            rows.push(b.finish()?);
        }
        Ok(rows)
    }

    /// `user_defined_types`: composite types only (PG `relkind = 'c'`). Only the four columns PG
    /// fills are set; the rest stay NULL.
    pub(super) fn user_defined_types(&self, s: &'static SystemRel) -> Result<Vec<Row>> {
        let mut rows = Vec::new();
        for rel in self.composites() {
            if !self.type_usable(rel)? {
                continue;
            }
            let mut b = RowBuilder::new(s);
            b.set("user_defined_type_catalog", d::text(&self.db_name))
                .set("user_defined_type_schema", d::text(self.ns_name(rel.namespace)?))
                .set("user_defined_type_name", d::text(&rel.name))
                .set("user_defined_type_category", d::text("STRUCTURED"))
                .set("is_instantiable", yes_no(true));
            rows.push(b.finish()?);
        }
        Ok(rows)
    }

    /// `attributes`: the non-dropped attributes of visible composite types, in attnum order.
    pub(super) fn attributes(&self, s: &'static SystemRel) -> Result<Vec<Row>> {
        let mut rows = Vec::new();
        for rel in self.composites() {
            if !self.type_usable(rel)? {
                continue;
            }
            let udt_schema = self.ns_name(rel.namespace)?;
            for col in rel.columns.iter().filter(|c| !c.dropped) {
                let oid = col.type_id.oid;
                let info = describe_type_for_info_schema(self.env, oid, col.type_id.typmod)?;
                let (decl_schema, decl_name) = self.declared_type_name(oid)?;
                // `data_type` of attributes looks at the DECLARED type: ARRAY, the format_type() text
                // for pg_catalog types, and USER-DEFINED for everything else.
                let data_type = if self.is_array_type(oid)? {
                    "ARRAY".to_string()
                } else if decl_schema == "pg_catalog" {
                    describe_type_for_info_schema(self.env, oid, -1)?.data_type
                } else {
                    "USER-DEFINED".to_string()
                };
                let domain_not_null = matches!(
                    self.snap.type_obj(oid).map(|t| &t.def),
                    Some(TypeDef::Domain { not_null: true, .. })
                );
                let nullable = !(col.not_null || domain_not_null);
                let collation = self.collation_names(col.collation)?;
                let mut b = RowBuilder::new(s);
                b.set("udt_catalog", d::text(&self.db_name))
                    .set("udt_schema", d::text(udt_schema))
                    .set("udt_name", d::text(&rel.name))
                    .set("attribute_name", d::text(&col.name))
                    .set("ordinal_position", d::int4(i32::from(col.attnum)))
                    .set("attribute_default", Datum::Null)
                    .set("is_nullable", yes_no(nullable))
                    .set("data_type", d::text(&data_type))
                    .set("character_maximum_length", d::opt_int4(info.character_maximum_length))
                    .set("character_octet_length", d::opt_int4(info.character_octet_length))
                    .set("character_set_catalog", Datum::Null)
                    .set("character_set_schema", Datum::Null)
                    .set("character_set_name", Datum::Null)
                    .set("collation_catalog", match &collation {
                        Some(_) => d::text(&self.db_name),
                        None => Datum::Null,
                    })
                    .set("collation_schema", d::opt_text(collation.as_ref().map(|c| c.0.as_str())))
                    .set("collation_name", d::opt_text(collation.as_ref().map(|c| c.1.as_str())))
                    .set("numeric_precision", d::opt_int4(info.numeric_precision))
                    .set("numeric_precision_radix", d::opt_int4(info.numeric_precision_radix))
                    .set("numeric_scale", d::opt_int4(info.numeric_scale))
                    .set("datetime_precision", d::opt_int4(info.datetime_precision))
                    .set("interval_type", d::opt_text(info.interval_type.as_deref()))
                    .set("interval_precision", Datum::Null)
                    .set("attribute_udt_catalog", d::text(&self.db_name))
                    .set("attribute_udt_schema", d::text(&decl_schema))
                    .set("attribute_udt_name", d::text(&decl_name))
                    .set("scope_catalog", Datum::Null)
                    .set("scope_schema", Datum::Null)
                    .set("scope_name", Datum::Null)
                    .set("maximum_cardinality", Datum::Null)
                    .set("dtd_identifier", d::text(&col.attnum.to_string()))
                    .set("is_derived_reference_attribute", yes_no(false));
                rows.push(b.finish()?);
            }
        }
        Ok(rows)
    }

    /// Whether the user may see what happens on writes to `rel`: its owner's role, or any of `table` on
    /// the table, or INSERT, UPDATE or REFERENCES on a column `column` accepts.
    fn writes_visible(&self, rel: &Relation, table: u32, column: &dyn Fn(i16) -> bool) -> Result<bool> {
        if self.has_role_usage(rel.owner)? || self.any_privilege(rel.owner, &relation_acl(rel)?, table)? {
            return Ok(true);
        }
        for col in rel.columns.iter().filter(|c| !c.dropped && column(c.attnum)) {
            let acl = acl::effective_acl(AclObject::Column, rel.owner, col.acl.as_ref())?;
            if self.any_privilege(rel.owner, &acl, COLUMN_WRITE)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `triggers`: one row per INSERT, DELETE or UPDATE event of each trigger (TRUNCATE is not in the
    /// standard), in the order the view's window function leaves them.
    pub(super) fn triggers(&self, s: &'static SystemRel) -> Result<Vec<Row>> {
        let mut found = Vec::new();
        for t in self.snap.data().triggers.values() {
            let Some(rel) = self.snap.relation(t.relation) else { continue };
            if !self.writes_visible(rel, TABLE_ANY & !acl_mode::SELECT, &|_| true)? {
                continue;
            }
            for e in t.events.iter().filter(|e| **e != TriggerEvent::Truncate) {
                let group = (self.ns_name(rel.namespace)?, rel.name.as_str(), e.type_bit(), t.row, t.type_bits() & 66);
                found.push((group, t.name.as_str(), t, rel, *e));
            }
        }
        found.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        let mut rows = Vec::with_capacity(found.len());
        let mut order = 0;
        let mut previous = None;
        for (group, name, t, rel, event) in found {
            order = if previous == Some(group) { order + 1 } else { 1 };
            previous = Some(group);
            let statement = deparse::trigger_action_statement(self.env, t)?;
            let condition = match &t.when {
                Some(w) if self.has_role_usage(rel.owner)? => Some(self.env.list_stored(TextOwner::Trigger(rel.oid), w)),
                _ => None,
            };
            let mut b = RowBuilder::new(s);
            b.set("trigger_catalog", d::text(&self.db_name))
                .set("trigger_schema", d::text(group.0))
                .set("trigger_name", d::text(name))
                .set("event_manipulation", d::text(event.sql()))
                .set("event_object_catalog", d::text(&self.db_name))
                .set("event_object_schema", d::text(group.0))
                .set("event_object_table", d::text(&rel.name))
                .set("action_order", d::int4(order))
                .set("action_condition", d::opt_text(condition.as_deref()))
                .set("action_statement", d::text(&statement))
                .set("action_orientation", d::text(if t.row { "ROW" } else { "STATEMENT" }))
                .set("action_timing", d::text(t.timing.sql()))
                .set("action_reference_old_table", d::opt_text(t.old_table.as_deref()))
                .set("action_reference_new_table", d::opt_text(t.new_table.as_deref()));
            rows.push(b.finish()?);
        }
        Ok(rows)
    }

    /// `triggered_update_columns`: the `UPDATE OF` columns.
    pub(super) fn triggered_update_columns(&self, s: &'static SystemRel) -> Result<Vec<Row>> {
        let mut rows = Vec::new();
        for t in self.snap.data().triggers.values() {
            let Some(rel) = self.snap.relation(t.relation) else { continue };
            for attnum in &t.columns {
                let Some(col) = rel.column(*attnum) else { continue };
                if !self.writes_visible(rel, COLUMN_WRITE, &|a| a == *attnum)? {
                    continue;
                }
                let schema = self.ns_name(rel.namespace)?;
                let mut b = RowBuilder::new(s);
                b.set("trigger_catalog", d::text(&self.db_name))
                    .set("trigger_schema", d::text(schema))
                    .set("trigger_name", d::text(&t.name))
                    .set("event_object_catalog", d::text(&self.db_name))
                    .set("event_object_schema", d::text(schema))
                    .set("event_object_table", d::text(&rel.name))
                    .set("event_object_column", d::text(&col.name));
                rows.push(b.finish()?);
            }
        }
        Ok(rows)
    }

    /// `sequences`: user sequences that are not identity sequences (identity sequences hang off an
    /// internal dependency and are excluded by PG's NOT EXISTS clause).
    pub(super) fn sequences(&self, s: &'static SystemRel) -> Result<Vec<Row>> {
        let mut rows = Vec::new();
        for seq in self.snap.data().sequences.values() {
            if seq.identity {
                continue;
            }
            let acl = acl::effective_acl(AclObject::Sequence, seq.owner, seq.acl.as_ref())?;
            let visible = self.has_role_usage(seq.owner)? || self.any_privilege(seq.owner, &acl, SEQUENCE_ANY)?;
            if !visible {
                continue;
            }
            // format_type(seqtypid) and _pg_numeric_precision: sequences are int2, int4 or int8.
            let (data_type, precision) = match seq.type_oid {
                oids::INT2 => ("smallint", 16),
                oids::INT4 => ("integer", 32),
                _ => ("bigint", 64),
            };
            let mut b = RowBuilder::new(s);
            b.set("sequence_catalog", d::text(&self.db_name))
                .set("sequence_schema", d::text(self.ns_name(seq.namespace)?))
                .set("sequence_name", d::text(&seq.name))
                .set("data_type", d::text(data_type))
                .set("numeric_precision", d::int4(precision))
                .set("numeric_precision_radix", d::int4(2))
                .set("numeric_scale", d::int4(0))
                .set("start_value", d::text(&seq.start.to_string()))
                .set("minimum_value", d::text(&seq.min.to_string()))
                .set("maximum_value", d::text(&seq.max.to_string()))
                .set("increment", d::text(&seq.increment.to_string()))
                .set("cycle_option", yes_no(seq.cycle));
            rows.push(b.finish()?);
        }
        Ok(rows)
    }
}
