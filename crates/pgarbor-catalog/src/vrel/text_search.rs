//! Text-search catalog projections of the statement snapshot and the pinned builtin metadata.
use super::{Row, ScanContext, ScanRequest, VirtualRelation};
use crate::builtin::{relid, PG_CATALOG_NAMESPACE};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::Datum::{Int4, Null, Oid as OidDatum, Text};

pub(super) const RELATIONS: &[&dyn VirtualRelation] = &[
    &TextSearch(relid::PG_TS_CONFIG),
    &TextSearch(relid::PG_TS_CONFIG_MAP),
    &TextSearch(relid::PG_TS_PARSER),
    &TextSearch(relid::PG_TS_DICT),
    &TextSearch(relid::PG_TS_TEMPLATE),
];

struct TextSearch(Oid);

impl VirtualRelation for TextSearch {
    fn oid(&self) -> Oid {
        self.0
    }

    fn scan(&self, ctx: &ScanContext, _: &ScanRequest) -> Result<Vec<Row>> {
        Ok(match self.0 {
            relid::PG_TS_CONFIG => ctx
                .env
                .ts_configs()
                .map(|c| {
                    vec![
                        OidDatum(c.oid),
                        Text(c.name),
                        OidDatum(c.namespace),
                        OidDatum(c.owner),
                        OidDatum(c.parser),
                    ]
                })
                .collect(),
            relid::PG_TS_CONFIG_MAP => {
                let mut rows = Vec::new();
                for config in ctx.env.ts_configs() {
                    for (token, chain) in config.mappings {
                        rows.extend(chain.into_iter().enumerate().map(|(i, dict)| {
                            vec![OidDatum(config.oid), Int4(token), Int4(i as i32 + 1), OidDatum(dict)]
                        }));
                    }
                }
                rows
            }
            relid::PG_TS_PARSER => ctx
                .env
                .ts_parsers()
                .map(|p| {
                    let mut row = vec![OidDatum(p.oid), Text(p.name), OidDatum(p.namespace)];
                    row.extend([p.start, p.token, p.end, p.headline, p.lextype].map(OidDatum));
                    row
                })
                .collect(),
            relid::PG_TS_DICT => ctx
                .env
                .ts_dicts()
                .map(|d| {
                    vec![
                        OidDatum(d.oid),
                        Text(d.name),
                        OidDatum(d.namespace),
                        OidDatum(d.owner),
                        OidDatum(d.template),
                        d.options.map_or(Null, Text),
                    ]
                })
                .collect(),
            relid::PG_TS_TEMPLATE => ctx
                .env
                .ts_templates()
                .map(|t| {
                    vec![OidDatum(t.oid), Text(t.name), OidDatum(t.namespace), OidDatum(t.init), OidDatum(t.lexize)]
                })
                .collect(),
            _ => return Err(PgError::internal("invalid text search virtual relation")),
        })
    }
}
