//! Objects of the `btree_gist` extension.

use super::super::contrib::{f, op, FunctionSpec, OpClassSpec, OperatorSpec, Script, TypeSpec, FnAttrs, OpMeta};

const fn key_type(name: &'static str, len: i16, storage: u8) -> TypeSpec {
    let (in_fn, out_fn) = match len {
        2 => ("gbtreekey2_in", "gbtreekey2_out"),
        4 => ("gbtreekey4_in", "gbtreekey4_out"),
        8 => ("gbtreekey8_in", "gbtreekey8_out"),
        16 => ("gbtreekey16_in", "gbtreekey16_out"),
        32 => ("gbtreekey32_in", "gbtreekey32_out"),
        _ => ("gbtreekey_var_in", "gbtreekey_var_out"),
    };
    TypeSpec { name, io: [in_fn, out_fn, "", ""], len, align: b'i', category: b'U', storage, collatable: false }
}

const fn key_in(name: &'static str, ret: &'static str) -> FunctionSpec {
    f(name, &[("cstring", "", b'i')], ret, "gbtreekey_in", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' })
}

macro_rules! key_out {
    ($name:expr, $arg:expr) => {
        f($name, &[($arg, "", b'i')], "cstring", "gbtreekey_out", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' })
    };
}

macro_rules! dist_fn {
    ($name:expr, $ty:expr, $ret:expr) => {
        f($name, &[($ty, "", b'i'), ($ty, "", b'i')], $ret, $name, FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' })
    };
}

const fn dist_op(ty: &'static str, func: &'static str) -> OperatorSpec {
    op("<->", ty, ty, func, OpMeta { commutator: "<->", negator: "", restrict: "", join: "", hashes: false, merges: false })
}

const fn fn_1(name: &'static str, ret: &'static str, parallel: u8) -> FunctionSpec {
    f(name, &[("internal", "", b'i')], ret, name, FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel })
}

const fn fn_2(name: &'static str, ret: &'static str, parallel: u8) -> FunctionSpec {
    f(name, &[("internal", "", b'i'), ("internal", "", b'i')], ret, name, FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel })
}

const fn fn_3(name: &'static str, ret: &'static str, parallel: u8) -> FunctionSpec {
    f(name, &[("internal", "", b'i'), ("internal", "", b'i'), ("internal", "", b'i')], ret, name, FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel })
}

macro_rules! fn_same {
    ($name:expr, $key:expr, $par:expr) => {
        f($name, &[($key, "", b'i'), ($key, "", b'i'), ("internal", "", b'i')], "internal", $name, FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: $par })
    };
}

macro_rules! fn_consistent {
    ($name:expr, $ty:expr, $par:expr) => {
        f($name, &[("internal", "", b'i'), ($ty, "", b'i'), ("int2", "", b'i'), ("oid", "", b'i'), ("internal", "", b'i')], "bool", $name, FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: $par })
    };
}

macro_rules! fn_distance {
    ($name:expr, $ty:expr) => {
        f($name, &[("internal", "", b'i'), ($ty, "", b'i'), ("int2", "", b'i'), ("oid", "", b'i'), ("internal", "", b'i')], "float8", $name, FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' })
    };
}

const fn fn_sortsupport(name: &'static str) -> FunctionSpec {
    fn_1(name, "void", b's')
}

macro_rules! op_list {
    ($op_ty:expr) => {
        &[
            (1, "<", $op_ty, $op_ty, ""),
            (2, "<=", $op_ty, $op_ty, ""),
            (3, "=", $op_ty, $op_ty, ""),
            (4, ">=", $op_ty, $op_ty, ""),
            (5, ">", $op_ty, $op_ty, ""),
            (6, "<>", $op_ty, $op_ty, ""),
        ]
    };
    ($op_ty:expr, $dist_fam:expr) => {
        &[
            (1, "<", $op_ty, $op_ty, ""),
            (2, "<=", $op_ty, $op_ty, ""),
            (3, "=", $op_ty, $op_ty, ""),
            (4, ">=", $op_ty, $op_ty, ""),
            (5, ">", $op_ty, $op_ty, ""),
            (6, "<>", $op_ty, $op_ty, ""),
            (15, "<->", $op_ty, $op_ty, $dist_fam),
        ]
    };
}

macro_rules! gbt_opclass {
    (
        $name:expr, $ty:expr, $op_ty:expr, $cons_ty:expr, $key:expr,
        ($($dist_fam:expr)?),
        $cons:expr, $union:expr, $comp:expr, $decomp:expr,
        $pen:expr, $pick:expr, $same:expr,
        [$($dist:expr)?], [$($fetch:expr)?]
        $(, extra: $sort:expr)?
    ) => {
        OpClassSpec {
            name: $name,
            method: "gist",
            ty: $ty,
            default: true,
            storage: $key,
            operators: op_list!($op_ty $(, $dist_fam)?),
            functions: &[
                (1, $ty, $ty, $cons, &["internal", $cons_ty, "int2", "oid", "internal"]),
                (2, $ty, $ty, $union, &["internal", "internal"]),
                (3, $ty, $ty, $comp, &["internal"]),
                (4, $ty, $ty, $decomp, &["internal"]),
                (5, $ty, $ty, $pen, &["internal", "internal", "internal"]),
                (6, $ty, $ty, $pick, &["internal", "internal"]),
                (7, $ty, $ty, $same, &[$key, $key, "internal"]),
                $((8, $ty, $ty, $dist, &["internal", $cons_ty, "int2", "oid", "internal"]),)?
                $((9, $ty, $ty, $fetch, &["internal"]),)?
                $(
                    (11, $ty, $ty, $sort, &["internal"]),
                    (12, "any", "any", "gist_translate_cmptype_btree", &["int4"]),
                )?
            ],
        }
    };
}

/// Defines every `btree_gist` operator class once, emitting both its pre-v6 (`base_oc`) and
/// v6 (`v6_oc`, with sort support and `gist_translate_cmptype_btree`) descriptors.
macro_rules! define_opclasses {
    ($(
        $id:ident => (
            $name:expr, $ty:expr, $op_ty:expr, $cons_ty:expr, $key:expr,
            ($($dist_fam:expr)?),
            $cons:expr, $union:expr, $comp:expr, $decomp:expr,
            $pen:expr, $pick:expr, $same:expr,
            [$($dist:expr)?], [$($fetch:expr)?], $sort:expr
        );
    )*) => {
        mod base_oc {
            use super::*;
            $(pub(super) const $id: OpClassSpec = gbt_opclass!(
                $name, $ty, $op_ty, $cons_ty, $key, ($($dist_fam)?),
                $cons, $union, $comp, $decomp, $pen, $pick, $same,
                [$($dist)?], [$($fetch)?]
            );)*
        }
        mod v6_oc {
            use super::*;
            $(pub(super) const $id: OpClassSpec = gbt_opclass!(
                $name, $ty, $op_ty, $cons_ty, $key, ($($dist_fam)?),
                $cons, $union, $comp, $decomp, $pen, $pick, $same,
                [$($dist)?], [$($fetch)?], extra: $sort
            );)*
        }
    };
}

define_opclasses! {
    OID => ("gist_oid_ops", "oid", "oid", "oid", "gbtreekey8", ("oid_ops"), "gbt_oid_consistent", "gbt_oid_union", "gbt_oid_compress", "gbt_decompress", "gbt_oid_penalty", "gbt_oid_picksplit", "gbt_oid_same", ["gbt_oid_distance"], ["gbt_oid_fetch"], "gbt_oid_sortsupport");
    INT2 => ("gist_int2_ops", "int2", "int2", "int2", "gbtreekey4", ("integer_ops"), "gbt_int2_consistent", "gbt_int2_union", "gbt_int2_compress", "gbt_decompress", "gbt_int2_penalty", "gbt_int2_picksplit", "gbt_int2_same", ["gbt_int2_distance"], ["gbt_int2_fetch"], "gbt_int2_sortsupport");
    INT4 => ("gist_int4_ops", "int4", "int4", "int4", "gbtreekey8", ("integer_ops"), "gbt_int4_consistent", "gbt_int4_union", "gbt_int4_compress", "gbt_decompress", "gbt_int4_penalty", "gbt_int4_picksplit", "gbt_int4_same", ["gbt_int4_distance"], ["gbt_int4_fetch"], "gbt_int4_sortsupport");
    INT8 => ("gist_int8_ops", "int8", "int8", "int8", "gbtreekey16", ("integer_ops"), "gbt_int8_consistent", "gbt_int8_union", "gbt_int8_compress", "gbt_decompress", "gbt_int8_penalty", "gbt_int8_picksplit", "gbt_int8_same", ["gbt_int8_distance"], ["gbt_int8_fetch"], "gbt_int8_sortsupport");
    FLOAT4 => ("gist_float4_ops", "float4", "float4", "float4", "gbtreekey8", ("float_ops"), "gbt_float4_consistent", "gbt_float4_union", "gbt_float4_compress", "gbt_decompress", "gbt_float4_penalty", "gbt_float4_picksplit", "gbt_float4_same", ["gbt_float4_distance"], ["gbt_float4_fetch"], "gbt_float4_sortsupport");
    FLOAT8 => ("gist_float8_ops", "float8", "float8", "float8", "gbtreekey16", ("float_ops"), "gbt_float8_consistent", "gbt_float8_union", "gbt_float8_compress", "gbt_decompress", "gbt_float8_penalty", "gbt_float8_picksplit", "gbt_float8_same", ["gbt_float8_distance"], ["gbt_float8_fetch"], "gbt_float8_sortsupport");
    TIMESTAMP => ("gist_timestamp_ops", "timestamp", "timestamp", "timestamp", "gbtreekey16", ("interval_ops"), "gbt_ts_consistent", "gbt_ts_union", "gbt_ts_compress", "gbt_decompress", "gbt_ts_penalty", "gbt_ts_picksplit", "gbt_ts_same", ["gbt_ts_distance"], ["gbt_ts_fetch"], "gbt_ts_sortsupport");
    TIMESTAMPTZ => ("gist_timestamptz_ops", "timestamptz", "timestamptz", "timestamptz", "gbtreekey16", ("interval_ops"), "gbt_tstz_consistent", "gbt_ts_union", "gbt_tstz_compress", "gbt_decompress", "gbt_ts_penalty", "gbt_ts_picksplit", "gbt_ts_same", ["gbt_tstz_distance"], ["gbt_ts_fetch"], "gbt_ts_sortsupport");
    TIME => ("gist_time_ops", "time", "time", "time", "gbtreekey16", ("interval_ops"), "gbt_time_consistent", "gbt_time_union", "gbt_time_compress", "gbt_decompress", "gbt_time_penalty", "gbt_time_picksplit", "gbt_time_same", ["gbt_time_distance"], ["gbt_time_fetch"], "gbt_time_sortsupport");
    TIMETZ => ("gist_timetz_ops", "timetz", "timetz", "timetz", "gbtreekey16", (), "gbt_timetz_consistent", "gbt_time_union", "gbt_timetz_compress", "gbt_decompress", "gbt_time_penalty", "gbt_time_picksplit", "gbt_time_same", [], [], "gbt_time_sortsupport");
    DATE => ("gist_date_ops", "date", "date", "date", "gbtreekey8", ("integer_ops"), "gbt_date_consistent", "gbt_date_union", "gbt_date_compress", "gbt_decompress", "gbt_date_penalty", "gbt_date_picksplit", "gbt_date_same", ["gbt_date_distance"], ["gbt_date_fetch"], "gbt_date_sortsupport");
    INTERVAL => ("gist_interval_ops", "interval", "interval", "interval", "gbtreekey32", ("interval_ops"), "gbt_intv_consistent", "gbt_intv_union", "gbt_intv_compress", "gbt_intv_decompress", "gbt_intv_penalty", "gbt_intv_picksplit", "gbt_intv_same", ["gbt_intv_distance"], ["gbt_intv_fetch"], "gbt_intv_sortsupport");
    CASH => ("gist_cash_ops", "money", "money", "money", "gbtreekey16", ("money_ops"), "gbt_cash_consistent", "gbt_cash_union", "gbt_cash_compress", "gbt_decompress", "gbt_cash_penalty", "gbt_cash_picksplit", "gbt_cash_same", ["gbt_cash_distance"], ["gbt_cash_fetch"], "gbt_cash_sortsupport");
    MACADDR => ("gist_macaddr_ops", "macaddr", "macaddr", "macaddr", "gbtreekey16", (), "gbt_macad_consistent", "gbt_macad_union", "gbt_macad_compress", "gbt_decompress", "gbt_macad_penalty", "gbt_macad_picksplit", "gbt_macad_same", [], ["gbt_macad_fetch"], "gbt_macaddr_sortsupport");
    TEXT => ("gist_text_ops", "text", "text", "text", "gbtreekey_var", (), "gbt_text_consistent", "gbt_text_union", "gbt_text_compress", "gbt_var_decompress", "gbt_text_penalty", "gbt_text_picksplit", "gbt_text_same", [], ["gbt_var_fetch"], "gbt_text_sortsupport");
    BPCHAR => ("gist_bpchar_ops", "bpchar", "bpchar", "bpchar", "gbtreekey_var", (), "gbt_bpchar_consistent", "gbt_text_union", "gbt_bpchar_compress", "gbt_var_decompress", "gbt_text_penalty", "gbt_text_picksplit", "gbt_text_same", [], ["gbt_var_fetch"], "gbt_bpchar_sortsupport");
    BYTEA => ("gist_bytea_ops", "bytea", "bytea", "bytea", "gbtreekey_var", (), "gbt_bytea_consistent", "gbt_bytea_union", "gbt_bytea_compress", "gbt_var_decompress", "gbt_bytea_penalty", "gbt_bytea_picksplit", "gbt_bytea_same", [], ["gbt_var_fetch"], "gbt_bytea_sortsupport");
    NUMERIC => ("gist_numeric_ops", "numeric", "numeric", "numeric", "gbtreekey_var", (), "gbt_numeric_consistent", "gbt_numeric_union", "gbt_numeric_compress", "gbt_var_decompress", "gbt_numeric_penalty", "gbt_numeric_picksplit", "gbt_numeric_same", [], ["gbt_var_fetch"], "gbt_numeric_sortsupport");
    BIT => ("gist_bit_ops", "bit", "bit", "bit", "gbtreekey_var", (), "gbt_bit_consistent", "gbt_bit_union", "gbt_bit_compress", "gbt_var_decompress", "gbt_bit_penalty", "gbt_bit_picksplit", "gbt_bit_same", [], ["gbt_var_fetch"], "gbt_bit_sortsupport");
    VARBIT => ("gist_vbit_ops", "varbit", "varbit", "bit", "gbtreekey_var", (), "gbt_bit_consistent", "gbt_bit_union", "gbt_bit_compress", "gbt_var_decompress", "gbt_bit_penalty", "gbt_bit_picksplit", "gbt_bit_same", [], ["gbt_var_fetch"], "gbt_varbit_sortsupport");
    INET => ("gist_inet_ops", "inet", "inet", "inet", "gbtreekey16", (), "gbt_inet_consistent", "gbt_inet_union", "gbt_inet_compress", "gbt_decompress", "gbt_inet_penalty", "gbt_inet_picksplit", "gbt_inet_same", [], [], "gbt_inet_sortsupport");
    CIDR => ("gist_cidr_ops", "cidr", "inet", "inet", "gbtreekey16", (), "gbt_inet_consistent", "gbt_inet_union", "gbt_inet_compress", "gbt_decompress", "gbt_inet_penalty", "gbt_inet_picksplit", "gbt_inet_same", [], [], "gbt_inet_sortsupport");
    UUID => ("gist_uuid_ops", "uuid", "uuid", "uuid", "gbtreekey32", (), "gbt_uuid_consistent", "gbt_uuid_union", "gbt_uuid_compress", "gbt_decompress", "gbt_uuid_penalty", "gbt_uuid_picksplit", "gbt_uuid_same", [], ["gbt_uuid_fetch"], "gbt_uuid_sortsupport");
    MACADDR8 => ("gist_macaddr8_ops", "macaddr8", "macaddr8", "macaddr8", "gbtreekey16", (), "gbt_macad8_consistent", "gbt_macad8_union", "gbt_macad8_compress", "gbt_decompress", "gbt_macad8_penalty", "gbt_macad8_picksplit", "gbt_macad8_same", [], ["gbt_macad8_fetch"], "gbt_macad8_sortsupport");
    ENUM => ("gist_enum_ops", "anyenum", "anyenum", "anyenum", "gbtreekey8", (), "gbt_enum_consistent", "gbt_enum_union", "gbt_enum_compress", "gbt_decompress", "gbt_enum_penalty", "gbt_enum_picksplit", "gbt_enum_same", [], ["gbt_enum_fetch"], "gbt_enum_sortsupport");
    BOOL => ("gist_bool_ops", "bool", "bool", "bool", "gbtreekey2", (), "gbt_bool_consistent", "gbt_bool_union", "gbt_bool_compress", "gbt_decompress", "gbt_bool_penalty", "gbt_bool_picksplit", "gbt_bool_same", [], ["gbt_bool_fetch"], "gbt_bool_sortsupport");
}

macro_rules! gbt_fn_group {
    (
        cons($cons:expr, $ty:expr, $par:expr),
        first($first:expr),
        second($second:expr),
        pen($pen:expr),
        pick($pick:expr),
        union($union:expr, $key:expr),
        same($same:expr)
    ) => {
        &[
            fn_consistent!($cons, $ty, $par),
            fn_1($first, "internal", $par),
            fn_1($second, "internal", $par),
            fn_3($pen, "internal", $par),
            fn_2($pick, "internal", $par),
            fn_2($union, $key, $par),
            fn_same!($same, $key, $par),
        ]
    };
}

pub(crate) static SCRIPTS: &[Script] = &[
    Script {
        versions: (0, 6),
        types: &[
            key_type("gbtreekey4", 4, b'p'),
            key_type("gbtreekey8", 8, b'p'),
            key_type("gbtreekey16", 16, b'p'),
            key_type("gbtreekey32", 32, b'p'),
            key_type("gbtreekey_var", -1, b'x'),
        ],
        functions: &[
            key_in("gbtreekey4_in", "gbtreekey4"),
            key_out!("gbtreekey4_out", "gbtreekey4"),
            key_in("gbtreekey8_in", "gbtreekey8"),
            key_out!("gbtreekey8_out", "gbtreekey8"),
            key_in("gbtreekey16_in", "gbtreekey16"),
            key_out!("gbtreekey16_out", "gbtreekey16"),
            key_in("gbtreekey32_in", "gbtreekey32"),
            key_out!("gbtreekey32_out", "gbtreekey32"),
            key_in("gbtreekey_var_in", "gbtreekey_var"),
            key_out!("gbtreekey_var_out", "gbtreekey_var"),
            dist_fn!("cash_dist", "money", "money"),
            dist_fn!("date_dist", "date", "int4"),
            dist_fn!("float4_dist", "float4", "float4"),
            dist_fn!("float8_dist", "float8", "float8"),
            dist_fn!("int2_dist", "int2", "int2"),
            dist_fn!("int4_dist", "int4", "int4"),
            dist_fn!("int8_dist", "int8", "int8"),
            dist_fn!("interval_dist", "interval", "interval"),
            dist_fn!("oid_dist", "oid", "oid"),
            dist_fn!("time_dist", "time", "interval"),
            dist_fn!("ts_dist", "timestamp", "interval"),
            dist_fn!("tstz_dist", "timestamptz", "interval"),
            fn_consistent!("gbt_oid_consistent", "oid", b's'),
            fn_distance!("gbt_oid_distance", "oid"),
            fn_1("gbt_oid_fetch", "internal", b's'),
            fn_1("gbt_oid_compress", "internal", b's'),
            fn_1("gbt_decompress", "internal", b's'),
            fn_1("gbt_var_decompress", "internal", b's'),
            fn_1("gbt_var_fetch", "internal", b's'),
            fn_3("gbt_oid_penalty", "internal", b's'),
            fn_2("gbt_oid_picksplit", "internal", b's'),
            fn_2("gbt_oid_union", "gbtreekey8", b's'),
            fn_same!("gbt_oid_same", "gbtreekey8", b's'),
            fn_consistent!("gbt_int2_consistent", "int2", b's'),
            fn_distance!("gbt_int2_distance", "int2"),
            fn_1("gbt_int2_compress", "internal", b's'),
            fn_1("gbt_int2_fetch", "internal", b's'),
            fn_3("gbt_int2_penalty", "internal", b's'),
            fn_2("gbt_int2_picksplit", "internal", b's'),
            fn_2("gbt_int2_union", "gbtreekey4", b's'),
            fn_same!("gbt_int2_same", "gbtreekey4", b's'),
            fn_consistent!("gbt_int4_consistent", "int4", b's'),
            fn_distance!("gbt_int4_distance", "int4"),
            fn_1("gbt_int4_compress", "internal", b's'),
            fn_1("gbt_int4_fetch", "internal", b's'),
            fn_3("gbt_int4_penalty", "internal", b's'),
            fn_2("gbt_int4_picksplit", "internal", b's'),
            fn_2("gbt_int4_union", "gbtreekey8", b's'),
            fn_same!("gbt_int4_same", "gbtreekey8", b's'),
            fn_consistent!("gbt_int8_consistent", "int8", b's'),
            fn_distance!("gbt_int8_distance", "int8"),
            fn_1("gbt_int8_compress", "internal", b's'),
            fn_1("gbt_int8_fetch", "internal", b's'),
            fn_3("gbt_int8_penalty", "internal", b's'),
            fn_2("gbt_int8_picksplit", "internal", b's'),
            fn_2("gbt_int8_union", "gbtreekey16", b's'),
            fn_same!("gbt_int8_same", "gbtreekey16", b's'),
            fn_consistent!("gbt_float4_consistent", "float4", b's'),
            fn_distance!("gbt_float4_distance", "float4"),
            fn_1("gbt_float4_compress", "internal", b's'),
            fn_1("gbt_float4_fetch", "internal", b's'),
            fn_3("gbt_float4_penalty", "internal", b's'),
            fn_2("gbt_float4_picksplit", "internal", b's'),
            fn_2("gbt_float4_union", "gbtreekey8", b's'),
            fn_same!("gbt_float4_same", "gbtreekey8", b's'),
            fn_consistent!("gbt_float8_consistent", "float8", b's'),
            fn_distance!("gbt_float8_distance", "float8"),
            fn_1("gbt_float8_compress", "internal", b's'),
            fn_1("gbt_float8_fetch", "internal", b's'),
            fn_3("gbt_float8_penalty", "internal", b's'),
            fn_2("gbt_float8_picksplit", "internal", b's'),
            fn_2("gbt_float8_union", "gbtreekey16", b's'),
            fn_same!("gbt_float8_same", "gbtreekey16", b's'),
            fn_consistent!("gbt_ts_consistent", "timestamp", b's'),
            fn_distance!("gbt_ts_distance", "timestamp"),
            fn_consistent!("gbt_tstz_consistent", "timestamptz", b's'),
            fn_distance!("gbt_tstz_distance", "timestamptz"),
            fn_1("gbt_ts_compress", "internal", b's'),
            fn_1("gbt_tstz_compress", "internal", b's'),
            fn_1("gbt_ts_fetch", "internal", b's'),
            fn_3("gbt_ts_penalty", "internal", b's'),
            fn_2("gbt_ts_picksplit", "internal", b's'),
            fn_2("gbt_ts_union", "gbtreekey16", b's'),
            fn_same!("gbt_ts_same", "gbtreekey16", b's'),
            fn_consistent!("gbt_time_consistent", "time", b's'),
            fn_distance!("gbt_time_distance", "time"),
            fn_consistent!("gbt_timetz_consistent", "timetz", b's'),
            fn_1("gbt_time_compress", "internal", b's'),
            fn_1("gbt_timetz_compress", "internal", b's'),
            fn_1("gbt_time_fetch", "internal", b's'),
            fn_3("gbt_time_penalty", "internal", b's'),
            fn_2("gbt_time_picksplit", "internal", b's'),
            fn_2("gbt_time_union", "gbtreekey16", b's'),
            fn_same!("gbt_time_same", "gbtreekey16", b's'),
            fn_consistent!("gbt_date_consistent", "date", b's'),
            fn_distance!("gbt_date_distance", "date"),
            fn_1("gbt_date_compress", "internal", b's'),
            fn_1("gbt_date_fetch", "internal", b's'),
            fn_3("gbt_date_penalty", "internal", b's'),
            fn_2("gbt_date_picksplit", "internal", b's'),
            fn_2("gbt_date_union", "gbtreekey8", b's'),
            fn_same!("gbt_date_same", "gbtreekey8", b's'),
            fn_consistent!("gbt_intv_consistent", "interval", b's'),
            fn_distance!("gbt_intv_distance", "interval"),
            fn_1("gbt_intv_compress", "internal", b's'),
            fn_1("gbt_intv_decompress", "internal", b's'),
            fn_1("gbt_intv_fetch", "internal", b's'),
            fn_3("gbt_intv_penalty", "internal", b's'),
            fn_2("gbt_intv_picksplit", "internal", b's'),
            fn_2("gbt_intv_union", "gbtreekey32", b's'),
            fn_same!("gbt_intv_same", "gbtreekey32", b's'),
            fn_consistent!("gbt_cash_consistent", "money", b's'),
            fn_distance!("gbt_cash_distance", "money"),
            fn_1("gbt_cash_compress", "internal", b's'),
            fn_1("gbt_cash_fetch", "internal", b's'),
            fn_3("gbt_cash_penalty", "internal", b's'),
            fn_2("gbt_cash_picksplit", "internal", b's'),
            fn_2("gbt_cash_union", "gbtreekey16", b's'),
            fn_same!("gbt_cash_same", "gbtreekey16", b's'),
            fn_consistent!("gbt_macad_consistent", "macaddr", b's'),
            fn_1("gbt_macad_compress", "internal", b's'),
            fn_1("gbt_macad_fetch", "internal", b's'),
            fn_3("gbt_macad_penalty", "internal", b's'),
            fn_2("gbt_macad_picksplit", "internal", b's'),
            fn_2("gbt_macad_union", "gbtreekey16", b's'),
            fn_same!("gbt_macad_same", "gbtreekey16", b's'),
            fn_consistent!("gbt_text_consistent", "text", b's'),
            fn_consistent!("gbt_bpchar_consistent", "bpchar", b's'),
            fn_1("gbt_text_compress", "internal", b's'),
            fn_1("gbt_bpchar_compress", "internal", b's'),
            fn_3("gbt_text_penalty", "internal", b's'),
            fn_2("gbt_text_picksplit", "internal", b's'),
            fn_2("gbt_text_union", "gbtreekey_var", b's'),
            fn_same!("gbt_text_same", "gbtreekey_var", b's'),
            fn_consistent!("gbt_bytea_consistent", "bytea", b's'),
            fn_1("gbt_bytea_compress", "internal", b's'),
            fn_3("gbt_bytea_penalty", "internal", b's'),
            fn_2("gbt_bytea_picksplit", "internal", b's'),
            fn_2("gbt_bytea_union", "gbtreekey_var", b's'),
            fn_same!("gbt_bytea_same", "gbtreekey_var", b's'),
            fn_consistent!("gbt_numeric_consistent", "numeric", b's'),
            fn_1("gbt_numeric_compress", "internal", b's'),
            fn_3("gbt_numeric_penalty", "internal", b's'),
            fn_2("gbt_numeric_picksplit", "internal", b's'),
            fn_2("gbt_numeric_union", "gbtreekey_var", b's'),
            fn_same!("gbt_numeric_same", "gbtreekey_var", b's'),
            fn_consistent!("gbt_bit_consistent", "bit", b's'),
            fn_1("gbt_bit_compress", "internal", b's'),
            fn_3("gbt_bit_penalty", "internal", b's'),
            fn_2("gbt_bit_picksplit", "internal", b's'),
            fn_2("gbt_bit_union", "gbtreekey_var", b's'),
            fn_same!("gbt_bit_same", "gbtreekey_var", b's'),
            fn_consistent!("gbt_inet_consistent", "inet", b's'),
            fn_1("gbt_inet_compress", "internal", b's'),
            fn_3("gbt_inet_penalty", "internal", b's'),
            fn_2("gbt_inet_picksplit", "internal", b's'),
            fn_2("gbt_inet_union", "gbtreekey16", b's'),
            fn_same!("gbt_inet_same", "gbtreekey16", b's'),
        ],
        aggregates: &[],
        operators: &[
            dist_op("money", "cash_dist"),
            dist_op("date", "date_dist"),
            dist_op("float4", "float4_dist"),
            dist_op("float8", "float8_dist"),
            dist_op("int2", "int2_dist"),
            dist_op("int4", "int4_dist"),
            dist_op("int8", "int8_dist"),
            dist_op("interval", "interval_dist"),
            dist_op("oid", "oid_dist"),
            dist_op("time", "time_dist"),
            dist_op("timestamp", "ts_dist"),
            dist_op("timestamptz", "tstz_dist"),
        ],
        casts: &[],
        opclasses: &[],
    },
    Script {
        versions: (0, 5),
        types: &[],
        functions: &[],
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[
            base_oc::OID, base_oc::INT2, base_oc::INT4, base_oc::INT8, base_oc::FLOAT4, base_oc::FLOAT8,
            base_oc::TIMESTAMP, base_oc::TIMESTAMPTZ, base_oc::TIME, base_oc::TIMETZ, base_oc::DATE, base_oc::INTERVAL,
            base_oc::CASH, base_oc::MACADDR, base_oc::TEXT, base_oc::BPCHAR, base_oc::BYTEA, base_oc::NUMERIC,
            base_oc::BIT, base_oc::VARBIT, base_oc::INET, base_oc::CIDR,
        ],
    },
    Script {
        versions: (1, 6),
        types: &[],
        functions: gbt_fn_group!(
            cons("gbt_uuid_consistent", "uuid", b's'),
            first("gbt_uuid_fetch"),
            second("gbt_uuid_compress"),
            pen("gbt_uuid_penalty"),
            pick("gbt_uuid_picksplit"),
            union("gbt_uuid_union", "gbtreekey32"),
            same("gbt_uuid_same")
        ),
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[],
    },
    Script {
        versions: (1, 5),
        types: &[],
        functions: &[],
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[base_oc::UUID],
    },
    Script {
        versions: (2, 6),
        types: &[],
        functions: gbt_fn_group!(
            cons("gbt_macad8_consistent", "macaddr8", b's'),
            first("gbt_macad8_compress"),
            second("gbt_macad8_fetch"),
            pen("gbt_macad8_penalty"),
            pick("gbt_macad8_picksplit"),
            union("gbt_macad8_union", "gbtreekey16"),
            same("gbt_macad8_same")
        ),
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[],
    },
    Script {
        versions: (2, 5),
        types: &[],
        functions: &[],
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[base_oc::MACADDR8],
    },
    Script {
        versions: (3, 6),
        types: &[],
        functions: gbt_fn_group!(
            cons("gbt_enum_consistent", "anyenum", b's'),
            first("gbt_enum_compress"),
            second("gbt_enum_fetch"),
            pen("gbt_enum_penalty"),
            pick("gbt_enum_picksplit"),
            union("gbt_enum_union", "gbtreekey8"),
            same("gbt_enum_same")
        ),
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[],
    },
    Script {
        versions: (3, 5),
        types: &[],
        functions: &[],
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[base_oc::ENUM],
    },
    Script {
        versions: (5, 6),
        types: &[key_type("gbtreekey2", 2, b'p')],
        functions: &[
            key_in("gbtreekey2_in", "gbtreekey2"),
            key_out!("gbtreekey2_out", "gbtreekey2"),
            fn_consistent!("gbt_bool_consistent", "bool", b'u'),
            fn_1("gbt_bool_compress", "internal", b'u'),
            fn_1("gbt_bool_fetch", "internal", b'u'),
            fn_3("gbt_bool_penalty", "internal", b'u'),
            fn_2("gbt_bool_picksplit", "internal", b'u'),
            fn_2("gbt_bool_union", "gbtreekey2", b'u'),
            fn_same!("gbt_bool_same", "gbtreekey2", b'u'),
        ],
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[],
    },
    Script {
        versions: (5, 5),
        types: &[],
        functions: &[],
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[base_oc::BOOL],
    },
    Script {
        versions: (6, 6),
        types: &[],
        functions: &[
            fn_sortsupport("gbt_bit_sortsupport"),
            fn_sortsupport("gbt_varbit_sortsupport"),
            fn_sortsupport("gbt_bool_sortsupport"),
            fn_sortsupport("gbt_bytea_sortsupport"),
            fn_sortsupport("gbt_cash_sortsupport"),
            fn_sortsupport("gbt_date_sortsupport"),
            fn_sortsupport("gbt_enum_sortsupport"),
            fn_sortsupport("gbt_float4_sortsupport"),
            fn_sortsupport("gbt_float8_sortsupport"),
            fn_sortsupport("gbt_inet_sortsupport"),
            fn_sortsupport("gbt_int2_sortsupport"),
            fn_sortsupport("gbt_int4_sortsupport"),
            fn_sortsupport("gbt_int8_sortsupport"),
            fn_sortsupport("gbt_intv_sortsupport"),
            fn_sortsupport("gbt_macaddr_sortsupport"),
            fn_sortsupport("gbt_macad8_sortsupport"),
            fn_sortsupport("gbt_numeric_sortsupport"),
            fn_sortsupport("gbt_oid_sortsupport"),
            fn_sortsupport("gbt_text_sortsupport"),
            fn_sortsupport("gbt_bpchar_sortsupport"),
            fn_sortsupport("gbt_time_sortsupport"),
            fn_sortsupport("gbt_ts_sortsupport"),
            fn_sortsupport("gbt_uuid_sortsupport"),
            f("gist_translate_cmptype_btree", &[("int4", "", b'i')], "int2", "gist_translate_cmptype_btree", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
        ],
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[
            v6_oc::OID, v6_oc::INT2, v6_oc::INT4, v6_oc::INT8, v6_oc::FLOAT4, v6_oc::FLOAT8,
            v6_oc::TIMESTAMP, v6_oc::TIMESTAMPTZ, v6_oc::TIME, v6_oc::TIMETZ, v6_oc::DATE, v6_oc::INTERVAL,
            v6_oc::CASH, v6_oc::MACADDR, v6_oc::TEXT, v6_oc::BPCHAR, v6_oc::BYTEA, v6_oc::NUMERIC,
            v6_oc::BIT, v6_oc::VARBIT, v6_oc::INET, v6_oc::CIDR, v6_oc::UUID, v6_oc::MACADDR8,
            v6_oc::ENUM, v6_oc::BOOL,
        ],
    },
];
