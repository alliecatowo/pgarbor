//! Domain, usage, and `element_types` information_schema views (split from `is_columns.rs`).
use super::*;
// ---------------------------------------------------------------------------------------------
// domains (shared by domains, domain_constraints, domain_udt_usage, element_types)
// ---------------------------------------------------------------------------------------------

struct DomainRef<'a> {
    oid: Oid,
    name: &'a str,
    namespace: Oid,
    owner: Oid,
    acl: Option<&'a Acl>,
    default: Option<&'a str>,
}

/// Every domain: builtin (information_schema's five) then user, ascending OID.
fn all_domains(snap: &CatalogSnapshot) -> Vec<DomainRef<'_>> {
    let mut v = Vec::new();
    for t in catalog_data::TYPES.iter().filter(|t| t.typtype == b'd') {
        // `time_stamp` is the only builtin domain with a default (`DEFAULT current_timestamp(2)`).
        let default = if t.name == "time_stamp" && t.namespace == oids::INFORMATION_SCHEMA_NAMESPACE {
            Some("CURRENT_TIMESTAMP(2)")
        } else {
            None
        };
        v.push(DomainRef { oid: t.oid, name: t.name, namespace: t.namespace, owner: BOOTSTRAP_SUPERUSER, acl: None, default });
    }
    for t in snap.data().types.values() {
        if let TypeDef::Domain { default, .. } = &t.def {
            v.push(DomainRef {
                oid: t.oid,
                name: t.name.as_str(),
                namespace: t.namespace,
                owner: t.owner,
                acl: t.acl.as_ref(),
                default: default.as_ref().map(|e: &StoredExpr| e.sql.as_str()),
            });
        }
    }
    v
}

define_vrel!(
    /// Producer for `information_schema.domains`.
    pub IsDomains => relid::IS_DOMAINS; scan(self, ctx, _req) {
        let schema = self.schema()?;
        let cx = Cx::new(ctx)?;
        let mut rows = Vec::new();
        for dom in all_domains(cx.snap) {
            if !cx.type_usable(dom.owner, dom.acl)? {
                continue;
            }
            let info = registry::type_info(cx.env, dom.oid)?;
            let mut t = describe_type_for_info_schema(cx.env, dom.oid, -1)?;
            // A domain has no element type of its own, so it is never `ARRAY`: PG names a pg_catalog
            // base type and calls any other USER-DEFINED.
            let base = registry::type_info(cx.env, info.basetype)?;
            t.data_type = if base.namespace == oids::PG_CATALOG_NAMESPACE {
                names::display_name(cx.env, info.basetype)
            } else {
                "USER-DEFINED".to_string()
            };
            let mut b = RowBuilder::new(schema);
            b.set("domain_catalog", d::text(&cx.db))
                .set("domain_schema", d::text(cx.ns(dom.namespace)?))
                .set("domain_name", d::text(dom.name));
            put_type(&mut b, &t);
            put_collation(&mut b, &cx.db, cx.collation(info.collation)?.as_ref().map(|(ns, name)| (*ns, name.as_str())));
            b.set("domain_default", d::opt_text(dom.default))
                .set("udt_catalog", d::text(&cx.db))
                .set("udt_schema", d::text(&t.udt_schema))
                .set("udt_name", d::text(&t.udt_name))
                .set("dtd_identifier", d::text("1"));
            rows.push(b.finish()?);
        }
        Ok(rows)
});

define_vrel!(
    /// Producer for `information_schema.domain_constraints`.
    pub IsDomainConstraints => relid::IS_DOMAIN_CONSTRAINTS; scan(self, ctx, _req) {
        let schema = self.schema()?;
        let cx = Cx::new(ctx)?;
        let mut rows = Vec::new();
        let domains = all_domains(cx.snap);
        let push = |rows: &mut Vec<Row>,
                    con_schema: &str,
                    con_name: &str,
                    dom: &DomainRef<'_>,
                    deferrable: bool,
                    deferred: bool|
         -> Result<()> {
            let mut b = RowBuilder::new(schema);
            b.set("constraint_catalog", d::text(&cx.db))
                .set("constraint_schema", d::text(con_schema))
                .set("constraint_name", d::text(con_name))
                .set("domain_catalog", d::text(&cx.db))
                .set("domain_schema", d::text(cx.ns(dom.namespace)?))
                .set("domain_name", d::text(dom.name))
                .set("is_deferrable", d::text(yes_no(deferrable)))
                .set("initially_deferred", d::text(yes_no(deferred)));
            rows.push(b.finish()?);
            Ok(())
        };
        // information_schema's own domain CHECK constraints (pg_constraint rows in PG).
        for (dom_name, con_name) in
            [("cardinal_number", "cardinal_number_domain_check"), ("yes_or_no", "yes_or_no_check")]
        {
            if let Some(dom) =
                domains.iter().find(|x| x.name == dom_name && x.namespace == oids::INFORMATION_SCHEMA_NAMESPACE)
                && cx.type_usable(dom.owner, dom.acl)? {
                    let con_schema = cx.ns(oids::INFORMATION_SCHEMA_NAMESPACE)?;
                    push(&mut rows, con_schema, con_name, dom, false, false)?;
                }
        }
        for c in cx.snap.data().constraints.values() {
            if c.domain == 0 {
                continue;
            }
            let dom = match domains.iter().find(|x| x.oid == c.domain) {
                Some(x) => x,
                None => continue,
            };
            if !cx.type_usable(dom.owner, dom.acl)? {
                continue;
            }
            push(&mut rows, cx.ns(c.namespace)?, &c.name, dom, c.deferrable, c.initially_deferred)?;
        }
        Ok(rows)
});

define_vrel!(
    /// Producer for `information_schema.domain_udt_usage`.
    pub IsDomainUdtUsage => relid::IS_DOMAIN_UDT_USAGE; scan(self, ctx, _req) {
        let schema = self.schema()?;
        let cx = Cx::new(ctx)?;
        let mut rows = Vec::new();
        for dom in all_domains(cx.snap) {
            let info = registry::type_info(cx.env, dom.oid)?;
            let base = registry::type_info(cx.env, info.basetype)?;
            if !cx.has_role(cx.type_owner(info.basetype))? {
                continue;
            }
            let mut b = RowBuilder::new(schema);
            b.set("udt_catalog", d::text(&cx.db))
                .set("udt_schema", d::text(cx.ns(base.namespace)?))
                .set("udt_name", d::text(&base.name))
                .set("domain_catalog", d::text(&cx.db))
                .set("domain_schema", d::text(cx.ns(dom.namespace)?))
                .set("domain_name", d::text(dom.name));
            rows.push(b.finish()?);
        }
        Ok(rows)
});

// ---------------------------------------------------------------------------------------------
// column_domain_usage / column_udt_usage / column_column_usage
// ---------------------------------------------------------------------------------------------

define_vrel!(
    /// Producer for `information_schema.column_domain_usage`.
    pub IsColumnDomainUsage => relid::IS_COLUMN_DOMAIN_USAGE; scan(self, ctx, req) {
        let schema = self.schema()?;
        let cx = Cx::new(ctx)?;
        let want_table = text_filter(req, schema, "table_name");
        let mut rows = Vec::new();
        for rel in cx.relations() {
            if !is_column_relkind(rel.kind) || want_table.is_some_and(|w| w != rel.name) {
                continue;
            }
            let nsname = cx.ns(rel.namespace)?;
            for col in &rel.columns {
                if col.dropped || col.attnum <= 0 {
                    continue;
                }
                let info = registry::type_info(cx.env, col.type_id.oid)?;
                if info.typtype != b'd' || !cx.has_role(cx.type_owner(col.type_id.oid))? {
                    continue;
                }
                let mut b = RowBuilder::new(schema);
                b.set("domain_catalog", d::text(&cx.db))
                    .set("domain_schema", d::text(cx.ns(info.namespace)?))
                    .set("domain_name", d::text(&info.name))
                    .set("table_catalog", d::text(&cx.db))
                    .set("table_schema", d::text(nsname))
                    .set("table_name", d::text(&rel.name))
                    .set("column_name", d::text(&col.name));
                rows.push(b.finish()?);
            }
        }
        Ok(rows)
});

define_vrel!(
    /// Producer for `information_schema.column_udt_usage`.
    pub IsColumnUdtUsage => relid::IS_COLUMN_UDT_USAGE; scan(self, ctx, req) {
        let schema = self.schema()?;
        let cx = Cx::new(ctx)?;
        let want_table = text_filter(req, schema, "table_name");
        let mut rows = Vec::new();
        for rel in cx.relations() {
            if !is_column_relkind(rel.kind) || want_table.is_some_and(|w| w != rel.name) {
                continue;
            }
            let nsname = cx.ns(rel.namespace)?;
            for col in &rel.columns {
                if col.dropped || col.attnum <= 0 {
                    continue;
                }
                if !cx.has_role(cx.udt_owner(col.type_id.oid)?)? {
                    continue;
                }
                let info = registry::type_info(cx.env, col.type_id.oid)?;
                let shape = if info.typtype == b'd' { registry::type_info(cx.env, info.basetype)? } else { info };
                let mut b = RowBuilder::new(schema);
                b.set("udt_catalog", d::text(&cx.db))
                    .set("udt_schema", d::text(cx.ns(shape.namespace)?))
                    .set("udt_name", d::text(&shape.name))
                    .set("table_catalog", d::text(&cx.db))
                    .set("table_schema", d::text(nsname))
                    .set("table_name", d::text(&rel.name))
                    .set("column_name", d::text(&col.name));
                rows.push(b.finish()?);
            }
        }
        Ok(rows)
});

define_vrel!(
    /// Producer for `information_schema.column_column_usage`.
    pub IsColumnColumnUsage => relid::IS_COLUMN_COLUMN_USAGE; scan(self, ctx, req) {
        let schema = self.schema()?;
        let cx = Cx::new(ctx)?;
        let want_table = text_filter(req, schema, "table_name");
        let mut rows = Vec::new();
        // Builtin relations have no generated columns, so only user relations matter.
        for rel in cx.snap.user_relations() {
            if want_table.is_some_and(|w| w != rel.name) {
                continue;
            }
            if !rel.columns.iter().any(|c| c.generated.is_some() && !c.dropped) || !cx.has_role(rel.owner)? {
                continue;
            }
            let nsname = cx.ns(rel.namespace)?;
            let mut seen: Vec<(i16, i16)> = Vec::new();
            for ad in &rel.columns {
                if ad.dropped || ad.generated.is_none() {
                    continue;
                }
                let cd = match &ad.default {
                    Some(cd) => cd,
                    None => continue,
                };
                for dep in &cd.expr.depends_on {
                    if dep.class != ObjClass::Relation || dep.oid != rel.oid || dep.sub_id <= 0 {
                        continue;
                    }
                    let ac = match rel.columns.iter().find(|c| i32::from(c.attnum) == dep.sub_id) {
                        Some(c) if !c.dropped && c.attnum != ad.attnum => c,
                        _ => continue,
                    };
                    if seen.contains(&(ac.attnum, ad.attnum)) {
                        continue;
                    }
                    seen.push((ac.attnum, ad.attnum));
                    let mut b = RowBuilder::new(schema);
                    b.set("table_catalog", d::text(&cx.db))
                        .set("table_schema", d::text(nsname))
                        .set("table_name", d::text(&rel.name))
                        .set("column_name", d::text(&ac.name))
                        .set("dependent_column", d::text(&ad.name));
                    rows.push(b.finish()?);
                }
            }
        }
        Ok(rows)
});

// ---------------------------------------------------------------------------------------------
// element_types
// ---------------------------------------------------------------------------------------------

/// PG `nameconcatoid(name, oid)`: `<name>_<oid>`, the name clipped (on a char boundary) so the
/// result fits `NAMEDATALEN - 1` bytes.
pub(super) fn name_concat_oid(name: &str, oid: Oid) -> String {
    let suffix = format!("_{oid}");
    let avail = 63usize.saturating_sub(suffix.len());
    let mut end = name.len().min(avail);
    while end > 0 && !name.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &name[..end], suffix)
}

/// Element type of an array type, looking through domains (PG copies `typelem` into domains).
fn array_elem_of(env: &CatalogEnv, oid: Oid) -> Option<Oid> {
    let mut info = env.type_info(oid)?;
    for _ in 0..16 {
        if info.typtype != b'd' {
            break;
        }
        info = env.type_info(info.basetype)?;
    }
    if info.elem != 0 && info.len == -1 {
        Some(info.elem)
    } else {
        None
    }
}

/// One row of the inner UNION of the `element_types` view.
struct ElemSource<'a> {
    schema: &'a str,
    name: String,
    object_type: &'static str,
    dtd: i32,
    type_oid: Oid,
    collation: Oid,
}

define_vrel!(
    /// Producer for `information_schema.element_types`.
    pub IsElementTypes => relid::IS_ELEMENT_TYPES; scan(self, ctx, req) {
        let schema = self.schema()?;
        let cx = Cx::new(ctx)?;
        let want_name = text_filter(req, schema, "object_name");
        let mut sources: Vec<ElemSource<'_>> = Vec::new();

        // columns and attributes
        for rel in cx.relations() {
            let composite = rel.kind == RelKind::CompositeType;
            if !composite && !is_column_relkind(rel.kind) {
                continue;
            }
            if want_name.is_some_and(|w| w != rel.name) {
                continue;
            }
            let all_visible =
                if composite { cx.type_usable(rel.owner, cx.snap.unstored_type_acl(rel.rowtype))? } else { cx.relation_columns_visible(rel)? };
            let nsname = cx.ns(rel.namespace)?;
            for col in &rel.columns {
                if col.dropped || col.attnum <= 0 {
                    continue;
                }
                if !all_visible && !cx.column_any_privilege(rel, col)? {
                    continue;
                }
                sources.push(ElemSource {
                    schema: nsname,
                    name: rel.name.clone(),
                    object_type: if composite { "USER-DEFINED TYPE" } else { "TABLE" },
                    dtd: i32::from(col.attnum),
                    type_oid: col.type_id.oid,
                    collation: col.collation,
                });
            }
        }

        // domains
        for dom in all_domains(cx.snap) {
            if want_name.is_some_and(|w| w != dom.name) || !cx.type_usable(dom.owner, dom.acl)? {
                continue;
            }
            let info = registry::type_info(cx.env, dom.oid)?;
            sources.push(ElemSource {
                schema: cx.ns(dom.namespace)?,
                name: dom.name.to_string(),
                object_type: "DOMAIN",
                dtd: 1,
                type_oid: info.basetype,
                collation: info.collation,
            });
        }

        // routine parameters and result types
        for f in cx.snap.data().functions.values() {
            let name = name_concat_oid(&f.name, f.oid);
            if want_name.is_some_and(|w| w != name) || !cx.function_executable(f.owner, f.acl.as_ref())? {
                continue;
            }
            let nsname = cx.ns(f.namespace)?;
            for (i, a) in f.args.iter().enumerate() {
                sources.push(ElemSource {
                    schema: nsname,
                    name: name.clone(),
                    object_type: "ROUTINE",
                    dtd: i as i32 + 1,
                    type_oid: a.type_oid,
                    collation: 0,
                });
            }
            if f.kind != FuncKind::Procedure {
                sources.push(ElemSource {
                    schema: nsname,
                    name,
                    object_type: "ROUTINE",
                    dtd: 0,
                    type_oid: f.ret,
                    collation: 0,
                });
            }
        }
        for p in catalog_data::PROCS.iter() {
            let args: &[Oid] = if p.all_arg_types.is_empty() { p.arg_types } else { p.all_arg_types };
            let has_result = p.kind != ProcKind::Procedure;
            // Cheap pre-filter: skip routines whose types are all non-arrays before building names.
            if !args.iter().any(|t| array_elem_of(cx.env, *t).is_some())
                && !(has_result && array_elem_of(cx.env, p.ret).is_some())
            {
                continue;
            }
            let name = name_concat_oid(p.name, p.oid);
            if want_name.is_some_and(|w| w != name) {
                continue;
            }
            let nsname = cx.ns(p.namespace)?;
            for (i, t) in args.iter().enumerate() {
                sources.push(ElemSource {
                    schema: nsname,
                    name: name.clone(),
                    object_type: "ROUTINE",
                    dtd: i as i32 + 1,
                    type_oid: *t,
                    collation: 0,
                });
            }
            if has_result {
                sources.push(ElemSource {
                    schema: nsname,
                    name,
                    object_type: "ROUTINE",
                    dtd: 0,
                    type_oid: p.ret,
                    collation: 0,
                });
            }
        }

        let mut rows = Vec::new();
        for s in sources {
            let elem = match array_elem_of(cx.env, s.type_oid) {
                Some(e) => e,
                None => continue,
            };
            let einfo = registry::type_info(cx.env, elem)?;
            let data_type = if einfo.namespace == oids::PG_CATALOG_NAMESPACE {
                names::format_type(cx.env, elem, -1)?
            } else {
                "USER-DEFINED".to_string()
            };
            let mut b = RowBuilder::new(schema);
            b.set("object_catalog", d::text(&cx.db))
                .set("object_schema", d::text(s.schema))
                .set("object_name", d::text(&s.name))
                .set("object_type", d::text(s.object_type))
                .set("collection_type_identifier", d::text(&s.dtd.to_string()))
                .set("data_type", d::text(&data_type));
            put_collation(&mut b, &cx.db, cx.collation(s.collation)?.as_ref().map(|(ns, name)| (*ns, name.as_str())));
            b.set("udt_catalog", d::text(&cx.db))
                .set("udt_schema", d::text(cx.ns(einfo.namespace)?))
                .set("udt_name", d::text(&einfo.name))
                .set("dtd_identifier", d::text(&format!("a{}", s.dtd)));
            rows.push(b.finish()?);
        }
        Ok(rows)
});

