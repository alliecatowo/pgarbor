//! Object lists of the bundled extensions' install scripts, as PostgreSQL 18's catalogs record them.

use super::contrib::{cast, f, op, AggSpec, Script, TypeSpec};

pub(super) static HSTORE: Script = Script {
    types: &[
    ],
    functions: &[
    ],
    aggregates: &[
    ],
    operators: &[
    ],
    casts: &[
    ],
};

pub(super) static CITEXT: Script = Script {
    types: &[
        TypeSpec { name: "citext", io: ["citextin", "citextout", "citextrecv", "citextsend"], category: b'S', storage: b'x', collatable: true },
    ],
    functions: &[
        f("citextin", &[("cstring", "", b'i')], "citext", false, "textin", true, b'i', true, b's'),
        f("citextout", &[("citext", "", b'i')], "cstring", false, "textout", true, b'i', true, b's'),
        f("citextrecv", &[("internal", "", b'i')], "citext", false, "textrecv", true, b's', true, b's'),
        f("citextsend", &[("citext", "", b'i')], "bytea", false, "textsend", true, b's', true, b's'),
        f("citext", &[("bpchar", "", b'i')], "citext", false, "rtrim1", true, b'i', true, b's'),
        f("citext", &[("bool", "", b'i')], "citext", false, "booltext", true, b'i', true, b's'),
        f("citext", &[("inet", "", b'i')], "citext", false, "network_show", true, b'i', true, b's'),
        f("citext_eq", &[("citext", "", b'i'), ("citext", "", b'i')], "bool", false, "citext_eq", false, b'i', true, b's'),
        f("citext_ne", &[("citext", "", b'i'), ("citext", "", b'i')], "bool", false, "citext_ne", false, b'i', true, b's'),
        f("citext_lt", &[("citext", "", b'i'), ("citext", "", b'i')], "bool", false, "citext_lt", false, b'i', true, b's'),
        f("citext_le", &[("citext", "", b'i'), ("citext", "", b'i')], "bool", false, "citext_le", false, b'i', true, b's'),
        f("citext_gt", &[("citext", "", b'i'), ("citext", "", b'i')], "bool", false, "citext_gt", false, b'i', true, b's'),
        f("citext_ge", &[("citext", "", b'i'), ("citext", "", b'i')], "bool", false, "citext_ge", false, b'i', true, b's'),
        f("citext_cmp", &[("citext", "", b'i'), ("citext", "", b'i')], "int4", false, "citext_cmp", false, b'i', true, b's'),
        f("citext_hash", &[("citext", "", b'i')], "int4", false, "citext_hash", false, b'i', true, b's'),
        f("citext_smaller", &[("citext", "", b'i'), ("citext", "", b'i')], "citext", false, "citext_smaller", false, b'i', true, b's'),
        f("citext_larger", &[("citext", "", b'i'), ("citext", "", b'i')], "citext", false, "citext_larger", false, b'i', true, b's'),
        f("texticlike", &[("citext", "", b'i'), ("citext", "", b'i')], "bool", false, "texticlike", true, b'i', true, b's'),
        f("texticnlike", &[("citext", "", b'i'), ("citext", "", b'i')], "bool", false, "texticnlike", true, b'i', true, b's'),
        f("texticregexeq", &[("citext", "", b'i'), ("citext", "", b'i')], "bool", false, "texticregexeq", true, b'i', true, b's'),
        f("texticregexne", &[("citext", "", b'i'), ("citext", "", b'i')], "bool", false, "texticregexne", true, b'i', true, b's'),
        f("texticlike", &[("citext", "", b'i'), ("text", "", b'i')], "bool", false, "texticlike", true, b'i', true, b's'),
        f("texticnlike", &[("citext", "", b'i'), ("text", "", b'i')], "bool", false, "texticnlike", true, b'i', true, b's'),
        f("texticregexeq", &[("citext", "", b'i'), ("text", "", b'i')], "bool", false, "texticregexeq", true, b'i', true, b's'),
        f("texticregexne", &[("citext", "", b'i'), ("text", "", b'i')], "bool", false, "texticregexne", true, b'i', true, b's'),
        f("citext_pattern_lt", &[("citext", "", b'i'), ("citext", "", b'i')], "bool", false, "citext_pattern_lt", false, b'i', true, b's'),
        f("citext_pattern_le", &[("citext", "", b'i'), ("citext", "", b'i')], "bool", false, "citext_pattern_le", false, b'i', true, b's'),
        f("citext_pattern_gt", &[("citext", "", b'i'), ("citext", "", b'i')], "bool", false, "citext_pattern_gt", false, b'i', true, b's'),
        f("citext_pattern_ge", &[("citext", "", b'i'), ("citext", "", b'i')], "bool", false, "citext_pattern_ge", false, b'i', true, b's'),
        f("citext_pattern_cmp", &[("citext", "", b'i'), ("citext", "", b'i')], "int4", false, "citext_pattern_cmp", false, b'i', true, b's'),
        f("citext_hash_extended", &[("citext", "", b'i'), ("int8", "", b'i')], "int8", false, "citext_hash_extended", false, b'i', true, b's'),
    ],
    aggregates: &[
        AggSpec { name: "min", ty: "citext", transfn: "citext_smaller", sortop: "<" },
        AggSpec { name: "max", ty: "citext", transfn: "citext_larger", sortop: ">" },
    ],
    operators: &[
        op("<>", "citext", "citext", "citext_ne", "<>", "=", "neqsel", "neqjoinsel", false, false),
        op("=", "citext", "citext", "citext_eq", "=", "<>", "eqsel", "eqjoinsel", true, true),
        op(">", "citext", "citext", "citext_gt", "<", "<=", "scalargtsel", "scalargtjoinsel", false, false),
        op(">=", "citext", "citext", "citext_ge", "<=", "<", "scalargesel", "scalargejoinsel", false, false),
        op("<", "citext", "citext", "citext_lt", ">", ">=", "scalarltsel", "scalarltjoinsel", false, false),
        op("<=", "citext", "citext", "citext_le", ">=", ">", "scalarlesel", "scalarlejoinsel", false, false),
        op("!~", "citext", "citext", "texticregexne", "", "~", "icregexnesel", "icregexnejoinsel", false, false),
        op("~", "citext", "citext", "texticregexeq", "", "!~", "icregexeqsel", "icregexeqjoinsel", false, false),
        op("!~*", "citext", "citext", "texticregexne", "", "~*", "icregexnesel", "icregexnejoinsel", false, false),
        op("~*", "citext", "citext", "texticregexeq", "", "!~*", "icregexeqsel", "icregexeqjoinsel", false, false),
        op("!~~", "citext", "citext", "texticnlike", "", "~~", "icnlikesel", "icnlikejoinsel", false, false),
        op("~~", "citext", "citext", "texticlike", "", "!~~", "iclikesel", "iclikejoinsel", false, false),
        op("!~~*", "citext", "citext", "texticnlike", "", "~~*", "icnlikesel", "icnlikejoinsel", false, false),
        op("~~*", "citext", "citext", "texticlike", "", "!~~*", "iclikesel", "iclikejoinsel", false, false),
        op("!~", "citext", "text", "texticregexne", "", "~", "icregexnesel", "icregexnejoinsel", false, false),
        op("~", "citext", "text", "texticregexeq", "", "!~", "icregexeqsel", "icregexeqjoinsel", false, false),
        op("!~*", "citext", "text", "texticregexne", "", "~*", "icregexnesel", "icregexnejoinsel", false, false),
        op("~*", "citext", "text", "texticregexeq", "", "!~*", "icregexeqsel", "icregexeqjoinsel", false, false),
        op("!~~", "citext", "text", "texticnlike", "", "~~", "icnlikesel", "icnlikejoinsel", false, false),
        op("~~", "citext", "text", "texticlike", "", "!~~", "iclikesel", "iclikejoinsel", false, false),
        op("!~~*", "citext", "text", "texticnlike", "", "~~*", "icnlikesel", "icnlikejoinsel", false, false),
        op("~~*", "citext", "text", "texticlike", "", "!~~*", "iclikesel", "iclikejoinsel", false, false),
        op("~>~", "citext", "citext", "citext_pattern_gt", "~<~", "~<=~", "scalargtsel", "scalargtjoinsel", false, false),
        op("~>=~", "citext", "citext", "citext_pattern_ge", "~<=~", "~<~", "scalargtsel", "scalargtjoinsel", false, false),
        op("~<~", "citext", "citext", "citext_pattern_lt", "~>~", "~>=~", "scalarltsel", "scalarltjoinsel", false, false),
        op("~<=~", "citext", "citext", "citext_pattern_le", "~>=~", "~>~", "scalarltsel", "scalarltjoinsel", false, false),
    ],
    casts: &[
        cast("citext", "text", "", b'i', b'b'),
        cast("citext", "varchar", "", b'i', b'b'),
        cast("citext", "bpchar", "", b'a', b'b'),
        cast("text", "citext", "", b'a', b'b'),
        cast("varchar", "citext", "", b'a', b'b'),
        cast("bpchar", "citext", "citext", b'a', b'f'),
        cast("bool", "citext", "citext", b'a', b'f'),
        cast("inet", "citext", "citext", b'a', b'f'),
    ],
};

