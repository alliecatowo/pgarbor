//! Text-search catalog projections of the statement snapshot and the pinned builtin metadata.
use super::{Row, ScanContext, ScanRequest, VirtualRelation};
use crate::builtin::{relid, BOOTSTRAP_SUPERUSER, PG_CATALOG_NAMESPACE};
use crate::ddl::text_search::{builtin_dictionaries, DEFAULT_PARSER_ROW};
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
            relid::PG_TS_PARSER => {
                let (oid, name, functions) = DEFAULT_PARSER_ROW;
                let mut row = vec![OidDatum(oid), Text(name.into()), OidDatum(PG_CATALOG_NAMESPACE)];
                row.extend(functions.into_iter().map(OidDatum));
                vec![row]
            }
            relid::PG_TS_DICT => builtin_dictionaries()
                .map(|(oid, name, template, options)| {
                    vec![
                        OidDatum(oid),
                        Text(name),
                        OidDatum(PG_CATALOG_NAMESPACE),
                        OidDatum(BOOTSTRAP_SUPERUSER),
                        OidDatum(template),
                        options.map_or(Null, Text),
                    ]
                })
                .collect(),
            relid::PG_TS_TEMPLATE => [
                (3727, "simple", 3725, 3726),
                (3730, "synonym", 3728, 3729),
                (3733, "ispell", 3731, 3732),
                (3742, "thesaurus", 3740, 3741),
                (13234, "snowball", 13232, 13233),
            ]
            .into_iter()
            .map(|(oid, name, init, lexize)| {
                vec![
                    OidDatum(oid),
                    Text(name.into()),
                    OidDatum(PG_CATALOG_NAMESPACE),
                    OidDatum(init),
                    OidDatum(lexize),
                ]
            })
            .collect(),
            _ => return Err(PgError::internal("invalid text search virtual relation")),
        })
    }
}
