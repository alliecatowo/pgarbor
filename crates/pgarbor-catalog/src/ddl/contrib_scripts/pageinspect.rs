//! Objects of the `pageinspect` extension (`pageinspect--1.12.sql`).
//!
//! Native zero-dependency implementation backed by `crates/pgarbor-exec/src/contrib_inspect.rs`.
//! Exposes the core PG 18.7 page inspection functions with exact signatures, OUT column names,
//! types, volatility, strictness, parallel safety, and superuser-only grants.

use super::super::contrib::{f, Script, FnAttrs};

const PAGE_HEADER_ARGS: &[(&str, &str, u8)] = &[
    ("bytea", "page", b'i'),
    ("pg_lsn", "lsn", b'o'),
    ("int2", "checksum", b'o'),
    ("int2", "flags", b'o'),
    ("int4", "lower", b'o'),
    ("int4", "upper", b'o'),
    ("int4", "special", b'o'),
    ("int4", "pagesize", b'o'),
    ("int2", "version", b'o'),
    ("xid", "prune_xid", b'o'),
];

const HEAP_PAGE_ITEMS_ARGS: &[(&str, &str, u8)] = &[
    ("bytea", "page", b'i'),
    ("int2", "lp", b'o'),
    ("int2", "lp_off", b'o'),
    ("int2", "lp_flags", b'o'),
    ("int2", "lp_len", b'o'),
    ("xid", "t_xmin", b'o'),
    ("xid", "t_xmax", b'o'),
    ("int4", "t_field3", b'o'),
    ("tid", "t_ctid", b'o'),
    ("int4", "t_infomask2", b'o'),
    ("int4", "t_infomask", b'o'),
    ("int2", "t_hoff", b'o'),
    ("text", "t_bits", b'o'),
    ("oid", "t_oid", b'o'),
    ("bytea", "t_data", b'o'),
];

const BT_METAP_ARGS: &[(&str, &str, u8)] = &[
    ("text", "relname", b'i'),
    ("int4", "magic", b'o'),
    ("int4", "version", b'o'),
    ("int8", "root", b'o'),
    ("int8", "level", b'o'),
    ("int8", "fastroot", b'o'),
    ("int8", "fastlevel", b'o'),
    ("int8", "last_cleanup_num_delpages", b'o'),
    ("float8", "last_cleanup_num_tuples", b'o'),
    ("bool", "allequalimage", b'o'),
];

const BT_PAGE_STATS_ARGS: &[(&str, &str, u8)] = &[
    ("text", "relname", b'i'),
    ("int8", "blkno", b'i'),
    ("int8", "blkno", b'o'),
    ("char", "type", b'o'),
    ("int4", "live_items", b'o'),
    ("int4", "dead_items", b'o'),
    ("int4", "avg_item_size", b'o'),
    ("int4", "page_size", b'o'),
    ("int4", "free_size", b'o'),
    ("int8", "btpo_prev", b'o'),
    ("int8", "btpo_next", b'o'),
    ("int8", "btpo_level", b'o'),
    ("int4", "btpo_flags", b'o'),
];

const BT_PAGE_ITEMS_ARGS: &[(&str, &str, u8)] = &[
    ("text", "relname", b'i'),
    ("int8", "blkno", b'i'),
    ("int2", "itemoffset", b'o'),
    ("tid", "ctid", b'o'),
    ("int2", "itemlen", b'o'),
    ("bool", "nulls", b'o'),
    ("bool", "vars", b'o'),
    ("text", "data", b'o'),
    ("bool", "dead", b'o'),
    ("tid", "htid", b'o'),
    ("_tid", "tids", b'o'),
];

const BRIN_METAPAGE_INFO_ARGS: &[(&str, &str, u8)] = &[
    ("bytea", "page", b'i'),
    ("text", "magic", b'o'),
    ("int4", "version", b'o'),
    ("int4", "pagesperrange", b'o'),
    ("int8", "lastrevmappage", b'o'),
];

const HASH_METAPAGE_INFO_ARGS: &[(&str, &str, u8)] = &[
    ("bytea", "page", b'i'),
    ("int8", "magic", b'o'),
    ("int8", "version", b'o'),
    ("float8", "ntuples", b'o'),
    ("int4", "ffactor", b'o'),
    ("int4", "bsize", b'o'),
    ("int4", "bmsize", b'o'),
    ("int4", "bmshift", b'o'),
    ("int8", "maxbucket", b'o'),
    ("int8", "highmask", b'o'),
    ("int8", "lowmask", b'o'),
    ("int8", "ovflpoint", b'o'),
    ("int8", "firstfree", b'o'),
    ("int8", "nmaps", b'o'),
    ("oid", "procid", b'o'),
    ("_int8", "spares", b'o'),
    ("_int8", "mapp", b'o'),
];

const GIST_PAGE_OPAQUE_INFO_ARGS: &[(&str, &str, u8)] = &[
    ("bytea", "page", b'i'),
    ("pg_lsn", "lsn", b'o'),
    ("pg_lsn", "nsn", b'o'),
    ("int8", "rightlink", b'o'),
    ("_text", "flags", b'o'),
];

/// Version index 0 = `"1.12"`.
pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("get_raw_page", &[("text", "", b'i'), ("int8", "", b'i')], "bytea", "get_raw_page_1_9", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b'r' }),
        f(
            "get_raw_page",
            &[("text", "", b'i'), ("text", "", b'i'), ("int8", "", b'i')],
            "bytea",
            "get_raw_page_fork_1_9", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b'r' }),
        f("page_header", PAGE_HEADER_ARGS, "record", "page_header", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b's' }),
        f("heap_page_items", HEAP_PAGE_ITEMS_ARGS, "record", "heap_page_items", FnAttrs { retset: true, internal: false, volatility: b'v', strict: true, parallel: b's' }),
        f("bt_metap", BT_METAP_ARGS, "record", "bt_metap", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b'r' }),
        f("bt_page_stats", BT_PAGE_STATS_ARGS, "record", "bt_page_stats_1_9", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b'r' }),
        f("bt_page_items", BT_PAGE_ITEMS_ARGS, "record", "bt_page_items_1_9", FnAttrs { retset: true, internal: false, volatility: b'v', strict: true, parallel: b'r' }),
        f("fsm_page_contents", &[("bytea", "page", b'i')], "text", "fsm_page_contents", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b's' }),
        f("brin_metapage_info", BRIN_METAPAGE_INFO_ARGS, "record", "brin_metapage_info", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b's' }),
        f("hash_metapage_info", HASH_METAPAGE_INFO_ARGS, "record", "hash_metapage_info", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b's' }),
        f("gist_page_opaque_info", GIST_PAGE_OPAQUE_INFO_ARGS, "record", "gist_page_opaque_info", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b's' }),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];

/// Follow-up SQL restricting all `pageinspect` functions to superusers.
pub(crate) static SQL: &[&str] = &[
    "REVOKE ALL ON FUNCTION get_raw_page(text, int8) FROM PUBLIC",
    "REVOKE ALL ON FUNCTION get_raw_page(text, text, int8) FROM PUBLIC",
    "REVOKE ALL ON FUNCTION page_header(bytea) FROM PUBLIC",
    "REVOKE ALL ON FUNCTION heap_page_items(bytea) FROM PUBLIC",
    "REVOKE ALL ON FUNCTION bt_metap(text) FROM PUBLIC",
    "REVOKE ALL ON FUNCTION bt_page_stats(text, int8) FROM PUBLIC",
    "REVOKE ALL ON FUNCTION bt_page_items(text, int8) FROM PUBLIC",
    "REVOKE ALL ON FUNCTION fsm_page_contents(bytea) FROM PUBLIC",
    "REVOKE ALL ON FUNCTION brin_metapage_info(bytea) FROM PUBLIC",
    "REVOKE ALL ON FUNCTION hash_metapage_info(bytea) FROM PUBLIC",
    "REVOKE ALL ON FUNCTION gist_page_opaque_info(bytea) FROM PUBLIC",
];
