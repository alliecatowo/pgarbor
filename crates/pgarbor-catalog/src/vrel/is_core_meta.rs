//! Metadata, role, and composite-type `information_schema` producers extracted from `is_core`.
use super::*;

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
        for m in self.snap.data().memberships.values() {
            edges.insert((m.member, m.role, m.admin_option));
        }
        for row in builtin::AUTH_MEMBERS.rows.iter() {
            let col = |i: usize| row.get(i).copied().flatten();
            let roleid = text_oid(col(1))?;
            let member = text_oid(col(2))?;
            edges.insert((member, roleid, col(4) == Some("t")));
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
}
