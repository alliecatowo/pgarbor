//! Producer for `information_schema.transforms` matching PostgreSQL 18.6's view definition
//! (`contracts/reference/pg18/catalog_view_defs.csv`).

use super::rowbuild::{d, RowBuilder};
use super::{define_vrel, Row, VirtualRelation};
use crate::builtin::relid;
use pgarbor_common::Oid;
use pgarbor_types::catalog_data::builtin_proc;
use pgarbor_types::context::TypeEnv as _;

/// PG `nameconcatoid(name, oid)`: `name_<oid>`, clipping only the name part to fit `NAMEDATALEN`.
fn name_concat_oid(name: &str, oid: Oid) -> String {
    let suffix = format!("_{oid}");
    if name.len() + suffix.len() < 64 {
        return format!("{name}{suffix}");
    }
    let limit = 63 - suffix.len();
    let mut end = limit.min(name.len());
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &name[..end])
}

define_vrel!(
    /// Producer for `information_schema.transforms`.
    pub IsTransforms => relid::IS_TRANSFORMS; scan(self, ctx, _req) {
        let schema = self.schema()?;
        let snap = ctx.env.snapshot();
        let db_name = snap.database(ctx.env.database()).map(|db| db.name.as_str()).unwrap_or("");
        type TransformKey = (String, String, String, String, &'static str);
        let mut rows_keyed: Vec<(TransformKey, Row)> = Vec::new();
        for t in snap.transforms() {
            let Some(ty) = ctx.env.type_info(t.type_oid) else { continue };
            let Some(ty_ns) = snap.namespace(ty.namespace) else { continue };
            let Some(lang) = snap.language(t.language) else { continue };
            for (fn_oid, kind) in [(t.from_sql, "FROM SQL"), (t.to_sql, "TO SQL")] {
                if fn_oid == 0 {
                    continue;
                }
                let (fn_name, fn_ns_oid) = if let Some(b) = builtin_proc(fn_oid) {
                    (b.name, b.namespace)
                } else if let Some(u) = snap.function(fn_oid) {
                    (u.name.as_str(), u.namespace)
                } else {
                    continue;
                };
                let Some(fn_ns) = snap.namespace(fn_ns_oid) else { continue };
                let mut b = RowBuilder::new(schema);
                b.set("udt_catalog", d::text(db_name))
                    .set("udt_schema", d::text(&ty_ns.name))
                    .set("udt_name", d::text(&ty.name))
                    .set("specific_catalog", d::text(db_name))
                    .set("specific_schema", d::text(&fn_ns.name))
                    .set("specific_name", d::text(&name_concat_oid(fn_name, fn_oid)))
                    .set("group_name", d::text(&lang.name))
                    .set("transform_type", d::text(kind));
                rows_keyed.push((
                    (db_name.to_string(), ty_ns.name.clone(), ty.name.to_string(), lang.name.clone(), kind),
                    b.finish()?,
                ));
            }
        }
        rows_keyed.sort_by(|a, b| a.0.cmp(&b.0));
        rows_keyed.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
        Ok(rows_keyed.into_iter().map(|(_, r)| r).collect())
});

/// Registry slice.
pub static RELATIONS: &[&dyn VirtualRelation] = &[&IsTransforms];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ExtObject, Transform};
    use crate::testing;
    use crate::vrel::{ScanContext, ScanRequest};
    use pgarbor_types::{oids, Datum, IoConfig};

    #[test]
    fn lists_created_transforms_in_pg_order() {
        let (_kv, env) = testing::bootstrapped().unwrap();
        let from_oid = pgarbor_types::catalog_data::PROCS
            .iter()
            .find(|p| p.name == "prsd_lextype")
            .expect("prsd_lextype")
            .oid;
        let to_oid = pgarbor_types::catalog_data::PROCS
            .iter()
            .find(|p| p.name == "int4recv")
            .expect("int4recv")
            .oid;
        let mut data = env.snapshot().data().clone();
        data.ext.insert(
            99999,
            ExtObject::Transform(Transform {
                oid: 99999,
                type_oid: oids::INT4,
                language: 14, // sql
                from_sql: from_oid,
                to_sql: to_oid,
            }),
        );
        let new_snap = crate::snapshot::CatalogSnapshot::build(env.snapshot().version(), data).expect("build");
        let env = env.with_snapshot(new_snap);

        let sess = crate::session::NullSessionInfo;
        let io = IoConfig::default();
        let ctx = ScanContext { env: &env, session: &sess, io_config: &io };
        let rows = IsTransforms.scan(&ctx, &ScanRequest::all()).expect("scan");
        assert_eq!(rows.len(), 2);
        fn txt(r: &Row, i: usize) -> &str {
            match &r[i] {
                Datum::Text(s) => s.as_str(),
                other => panic!("expected text, got {other:?}"),
            }
        }
        assert_eq!(txt(&rows[0], 0), "postgres");
        assert_eq!(txt(&rows[0], 1), "pg_catalog");
        assert_eq!(txt(&rows[0], 2), "int4");
        assert_eq!(txt(&rows[0], 3), "postgres");
        assert_eq!(txt(&rows[0], 4), "pg_catalog");
        assert_eq!(txt(&rows[0], 5), format!("prsd_lextype_{from_oid}"));
        assert_eq!(txt(&rows[0], 6), "sql");
        assert_eq!(txt(&rows[0], 7), "FROM SQL");
        assert_eq!(txt(&rows[1], 5), format!("int4recv_{to_oid}"));
        assert_eq!(txt(&rows[1], 7), "TO SQL");
    }
}
