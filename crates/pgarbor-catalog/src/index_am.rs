//! What each index access method can do, and how one operator class turns a row into index entries.
//!
//! PostgreSQL describes an index access method with `IndexAmRoutine` flags (`amcanorder`,
//! `amcanunique`, ...) and a set of support functions per operator class. PGArbor keeps the flags as
//! methods of [`IndexMethod`] and names the support behavior of an operator class with a [`KeyRule`]:
//! the executor implements one entry extractor and one search per rule, and the planner only offers
//! an operator to an index when the operator belongs to the operator family of the key AND the rule
//! answers its strategy number ([`KeyRule::answers`]).
//!
//! An operator class without a rule is refused when the index is created (0A000): an index is never
//! accepted and then ignored.
//!
//! User operator classes, and access methods made by CREATE ACCESS METHOD, go through the same rules.
//! The method of a user access method is the one its handler function implements ([`method_of`]). A
//! btree class orders its index with its comparison function ([`KeyRule::Compared`]) unless it is a
//! builtin class under another name, a hash class hashes with its hash function ([`KeyRule::HashBy`]),
//! and the other methods take the rule of the support functions the class names.
use std::sync::OnceLock;

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::cast::lookup::is_binary_coercible;
use pgarbor_types::{contrib, keycodec, range, registry};
use pgarbor_types::{TypeEnv, TypeId};

use crate::builtin;
use crate::env::CatalogEnv;
use crate::model::IndexMethod;

#[path = "index_am_options.rs"]
mod index_am_options;
#[path = "index_am_ops.rs"]
mod index_am_ops;
#[path = "index_am_relopts.rs"]
mod index_am_relopts;
pub use self::index_am_ops::{
    btree_interpretations, btree_sibling, btree_strategy, compare_operator, distance_strategy,
    equality_operator, key_encoding_type, opclass_family, opclass_input_type, ordering_operator,
    returnable, row_equality_operator, search_strategy, strategy_operator, user_sort_operator,
    Compare,
};
pub use self::index_am_options::{opclass_real, validate_opclass_options};
pub use self::index_am_relopts::{
    bool_option, int_option, parse_bool_option, parse_reloption_int, split_option,
    validate_options, validate_vector_option_values, validate_vector_options, vector_am_of,
    vector_metric_of, VectorAm, VectorMetric,
};

impl IndexMethod {
    /// `amcanunique`.
    pub fn can_unique(self) -> bool {
        matches!(self, IndexMethod::Btree)
    }
    /// `amcanmulticol`.
    pub fn can_multicol(self) -> bool {
        !matches!(self, IndexMethod::Hash | IndexMethod::SpGist)
    }
    /// `amcaninclude`.
    pub fn can_include(self) -> bool {
        matches!(self, IndexMethod::Btree | IndexMethod::Gist | IndexMethod::SpGist)
    }
    /// `amcanorder`: ASC/DESC and NULLS FIRST/LAST have a meaning.
    pub fn can_order(self) -> bool {
        matches!(self, IndexMethod::Btree)
    }
    /// `amclusterable`.
    pub fn can_cluster(self) -> bool {
        matches!(self, IndexMethod::Btree | IndexMethod::Gist)
    }
    /// 0A000 `access method "hash" does not support unique indexes` (DefineIndex wording).
    pub fn unsupported(self, what: &str) -> PgError {
        unsupported(self.name(), what)
    }
}

/// [`IndexMethod::unsupported`] for the access method called `am`.
pub fn unsupported(am: &str, what: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("access method \"{am}\" does not support {what}"))
}

/// How the entries of one index key column are made and searched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyRule {
    /// Ordered keys (btree).
    Ordered,
    /// btree keys in the order of a user comparison function, which the key encoding cannot express:
    /// one entry per row that holds the key, put in order when it is read.
    Compared,
    /// One entry per row: a hash of the key. Answers `=` only; a match is always rechecked.
    Hash,
    /// Like `Hash`, with the hash function of a user operator class.
    HashBy,
    /// One summary (smallest key, largest key, NULLs seen) per range of rows; always rechecked.
    MinMax,
    /// GiST and SP-GiST: one entry per row and key that only tells NULL from non-NULL. A search
    /// returns every such row and the operator is rechecked on the heap row.
    Scan,
    /// One entry per distinct array element.
    GinArray,
    /// One entry per distinct key and scalar of a jsonb document; always rechecked.
    GinJsonb,
    /// One entry per path from the root to a scalar of a jsonb document; always rechecked.
    GinJsonbPath,
    /// One entry per distinct lexeme of a tsvector, for GIN and GiST `tsvector_ops`; always rechecked
    /// (`@@`, and `@@@` for GIN).
    TsVector,
    /// BRIN: at most `values_per_range` boundary values of intervals that cover the values of a range.
    MinMaxMulti,
    /// BRIN: a Bloom filter over the values of a range; answers equality only.
    Bloom,
}

impl KeyRule {
    /// Whether a search for `strategy` (`pg_amop.amopstrategy`) is implemented. The planner leaves an
    /// operator with any other strategy to the filter of a different scan.
    pub fn answers(self, strategy: i16) -> bool {
        match self {
            KeyRule::Ordered | KeyRule::Compared | KeyRule::MinMax | KeyRule::MinMaxMulti => (1..=5).contains(&strategy),
            KeyRule::Hash | KeyRule::HashBy | KeyRule::Bloom => strategy == 1,
            // The recheck evaluates the operator itself, so every search operator of the family works.
            KeyRule::Scan => true,
            KeyRule::GinArray => (1..=4).contains(&strategy),
            // `@>`, `?`, `?|`, `?&`, `@?`, `@@`.
            KeyRule::GinJsonb => matches!(strategy, 7 | 9 | 10 | 11 | 15 | 16),
            KeyRule::GinJsonbPath => matches!(strategy, 7 | 15 | 16),
            KeyRule::TsVector => matches!(strategy, 1 | 2),
        }
    }
    /// `amsearchnulls`: `IS NULL` and `IS NOT NULL` can be answered.
    pub fn answers_null_tests(self) -> bool {
        self.summarizes_values() || matches!(self, KeyRule::Scan)
    }

    /// The BRIN classes that keep something about the values of a range of rows.
    pub fn summarizes_values(self) -> bool {
        matches!(self, KeyRule::MinMax | KeyRule::MinMaxMulti | KeyRule::Bloom)
    }
}

/// A builtin `pg_opclass` row with parsed OIDs.
#[derive(Clone, Copy, Debug)]
pub struct BuiltinOpclass {
    pub oid: Oid,
    pub method: Oid,
    pub name: &'static str,
    pub namespace: Oid,
    pub family: Oid,
    pub input_type: Oid,
    pub is_default: bool,
}

/// Every builtin operator class, parsed once.
pub fn builtin_opclass_rows() -> &'static [BuiltinOpclass] {
    static ROWS: OnceLock<Vec<BuiltinOpclass>> = OnceLock::new();
    ROWS.get_or_init(|| {
        builtin::OPCLASSES
            .rows
            .iter()
            .filter_map(|r| {
                let cell = |i: usize| r.get(i).copied().flatten();
                let oid = |i: usize| cell(i).and_then(|s| s.parse::<Oid>().ok());
                Some(BuiltinOpclass {
                    oid: oid(0)?,
                    method: oid(1)?,
                    name: cell(2)?,
                    namespace: oid(3)?,
                    family: oid(5)?,
                    input_type: oid(6)?,
                    is_default: cell(7)? == "t",
                })
            })
            .collect()
    })
}

/// The builtin operator class with OID `oid`.
pub fn builtin_opclass(oid: Oid) -> Option<&'static BuiltinOpclass> {
    builtin_opclass_rows().iter().find(|r| r.oid == oid)
}

/// The builtin method behind access method `am`: itself, or the one whose handler function a user
/// index access method names. `None` for a table access method or a handler of another library.
///
/// pgvector's `hnsw` and `ivfflat` access methods are registered via `CREATE ACCESS METHOD` and
/// routed through `IndexMethod::Gist` here because `IndexMethod` has exhaustive matches outside
/// the vector lane (including `pgarbor-plan/src/scan_cost.rs:406`, `pgarbor-plan/src/bitmap.rs:145`,
/// `pgarbor-exec/src/index_method/mod.rs:87`, and `pgarbor-exec/src/analyze/sizes.rs:180`); callers
/// distinguish them with [`vector_am_of`] so `pg_am`, `pg_indexes`, `amvalidate`, introspection, and
/// `pg_relation_size` report `hnsw`/`ivfflat` accurately.
pub fn method_of(env: &CatalogEnv, am: Oid) -> Option<IndexMethod> {
    if let Some(a) = builtin::ACCESS_METHODS.iter().find(|a| a.oid == am) {
        return IndexMethod::from_name(a.name);
    }
    let user = env.snapshot().user_access_methods().into_iter().find(|a| a.oid == am && a.index)?;
    let sym = env
        .internal_symbol(user.handler)
        .or_else(|| {
            env.snapshot()
                .function(user.handler)
                .filter(|f| f.language == builtin::LANG_C && f.probin.is_none())
                .map(|f| f.body.as_str())
        })?;
    Some(match sym {
        "bthandler" => IndexMethod::Btree,
        "hashhandler" => IndexMethod::Hash,
        "gisthandler" | "hnswhandler" | "ivfflathandler" => IndexMethod::Gist,
        "ginhandler" => IndexMethod::Gin,
        "brinhandler" => IndexMethod::Brin,
        "spghandler" => IndexMethod::SpGist,
        _ => return None,
    })
}

/// Whether `am` is a user index access method backed by the `bloom` extension's `blhandler`.
///
/// Kept separate from [`method_of`] because `bloom` is not a core [`IndexMethod`] variant:
/// mapping it to `Hash` would misreport `amcanmulticol`/`amvalidate` and silently execute as a
/// hash index instead of returning `0A000` on `CREATE INDEX ... USING bloom`.
pub fn is_bloom_am(env: &CatalogEnv, am: Oid) -> bool {
    let Some(user) = env.snapshot().user_access_methods().into_iter().find(|a| a.oid == am && a.index) else {
        return false;
    };
    env.internal_symbol(user.handler)
        .or_else(|| {
            env.snapshot()
                .function(user.handler)
                .filter(|f| f.language == builtin::LANG_C && f.probin.is_none())
                .map(|f| f.body.as_str())
        })
        == Some("blhandler")
}

/// Support function `procnum` of `opclass` for its input type (PG `get_opfamily_proc`).
pub fn support_proc(env: &CatalogEnv, opclass: Oid, procnum: i16) -> Option<Oid> {
    let input = opclass_input_type(env, opclass)?;
    env.family_procs(opclass_family(env, opclass)?)
        .into_iter()
        .find(|p| p.lefttype == input && p.righttype == input && p.procnum == procnum)
        .map(|p| p.proc)
}

/// The builtin class a btree index with operator class `oid` behaves as: `oid` itself when builtin.
/// A user class qualifies when its comparison function is that of the builtin class its input type
/// would use, because that function alone decides the order; `None` for any other function.
pub fn equivalent_btree_opclass(env: &CatalogEnv, oid: Oid) -> Option<Oid> {
    if let Some(row) = builtin_opclass(oid) {
        return Some(row.oid);
    }
    let class = env.snapshot().user_opclass(oid)?;
    if class.key_type != 0 && class.key_type != class.input_type {
        return None;
    }
    let base = builtin_default(env, class.input_type, IndexMethod::Btree.am_oid())?;
    let compare = support_proc(env, oid, 1)?;
    (support_proc(env, base, 1) == Some(compare)).then_some(base)
}

/// PG `GetDefaultOpClass`: the default operator class of `type_oid` for access method `method`.
/// Domains use their base type; a type without its own class uses the class of the type it is
/// binary-coercible to (varchar -> text, cidr -> inet) or of its polymorphic kind. A user class for
/// exactly the type comes before a builtin class for its kind.
pub fn default_opclass(env: &CatalogEnv, type_oid: Oid, method: IndexMethod) -> Option<Oid> {
    default_opclass_of(env, type_oid, method.am_oid())
}

/// [`default_opclass`] for the access method with OID `am`.
pub fn default_opclass_of(env: &CatalogEnv, type_oid: Oid, am: Oid) -> Option<Oid> {
    let t = pgarbor_types::registry::base_type(env, type_oid);
    let user = || env.snapshot().user_opclasses().filter(move |c| c.method == am && c.is_default);
    if let Some(c) = user().find(|c| c.input_type == t) {
        return Some(c.oid);
    }
    let declared = |intype| user().find(|c| c.input_type == intype).map(|c| c.oid);
    default_by_kind(env, t, |intype| builtin_default_for(am, intype).or_else(|| declared(intype))).or_else(|| {
        let mut fits = user().filter(|c| is_binary_coercible(env, t, c.input_type).unwrap_or(false));
        // Several candidates and none of them exact: PostgreSQL picks none.
        let first = fits.next()?;
        fits.next().is_none().then_some(first.oid)
    })
}

/// The class whose functions compare and hash `type_oid` outside the indexes: the builtin default, or
/// the declared one of a type that has no builtin class.
pub fn type_opclass(env: &CatalogEnv, type_oid: Oid, am: Oid) -> Option<Oid> {
    builtin_default(env, type_oid, am).or_else(|| default_opclass_of(env, type_oid, am))
}

/// [`default_opclass_of`] among the builtin classes: the order that code outside the indexes knows.
/// A user class never counts, however it is declared, because its functions may order differently.
pub fn builtin_default(env: &CatalogEnv, type_oid: Oid, am: Oid) -> Option<Oid> {
    default_by_kind(env, type_oid, |intype| builtin_default_for(am, intype))
}

fn builtin_default_for(am: Oid, intype: Oid) -> Option<Oid> {
    builtin_opclass_rows().iter().find(|r| r.method == am && r.is_default && r.input_type == intype).map(|r| r.oid)
}

/// The class `find` has for `type_oid`, for the type it is binary-coercible to, or for its kind.
fn default_by_kind(env: &CatalogEnv, type_oid: Oid, find: impl Fn(Oid) -> Option<Oid>) -> Option<Oid> {
    let t = pgarbor_types::registry::base_type(env, type_oid);
    if let Some(o) = find(t) {
        return Some(o);
    }
    let coerced = match t {
        1043 => Some(25), // varchar -> text
        650 => Some(869), // cidr -> inet
        // reg* -> oid: regproc, regprocedure, regoper, regoperator, regclass, regtype, regrole,
        // regnamespace, regconfig, regdictionary, regcollation.
        24 | 2202..=2206 | 4096 | 4089 | 3734 | 3769 | 4191 => Some(26),
        _ => None,
    };
    if let Some(o) = coerced.and_then(&find) {
        return Some(o);
    }
    let info = env.type_info(t)?;
    let poly: Oid = if info.category == b'A' {
        2277 // anyarray
    } else {
        match info.typtype {
            b'e' => 3500, // anyenum
            b'c' => 2249, // record
            b'r' => 3831, // anyrange
            b'm' => 4537, // anymultirange
            _ => return None,
        }
    };
    find(poly)
}

/// The rule of operator class `opclass`, `None` when PGArbor has no implementation of it.
pub fn key_rule(env: &CatalogEnv, opclass: Oid) -> Option<KeyRule> {
    let Some(row) = builtin_opclass(opclass) else { return user_key_rule(env, opclass) };
    builtin_key_rule(row)
}

fn builtin_key_rule(row: &BuiltinOpclass) -> Option<KeyRule> {
    match row.method {
        // record_image_ops orders by the bytes of each field, not by the record's default comparison
        // (record_ops): its keys are ordered by the comparison function, as a user class's are.
        403 if row.name == "record_image_ops" => Some(KeyRule::Compared),
        403 => Some(KeyRule::Ordered),
        405 => Some(KeyRule::Hash),
        783 if row.name == "tsvector_ops" => Some(KeyRule::TsVector),
        783 | 4000 => Some(KeyRule::Scan),
        2742 => match row.name {
            "array_ops" => Some(KeyRule::GinArray),
            "jsonb_ops" => Some(KeyRule::GinJsonb),
            "jsonb_path_ops" => Some(KeyRule::GinJsonbPath),
            "tsvector_ops" => Some(KeyRule::TsVector),
            _ => None,
        },
        // Inclusion summaries are lossy: every range holding a value is read and rechecked.
        3580 if row.name.ends_with("_inclusion_ops") => Some(KeyRule::Scan),
        3580 if row.name.ends_with("_bloom_ops") => Some(KeyRule::Bloom),
        3580 if row.name.ends_with("_minmax_multi_ops") => Some(KeyRule::MinMaxMulti),
        3580 => row.name.ends_with("_minmax_ops").then_some(KeyRule::MinMax),
        _ => None,
    }
}

/// What the compress function of a user operator class refuses to index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyCheck {
    /// intarray's GiST classes: an array with a null element, and for `gist__int_ops` one with more
    /// distinct elements than its leaf keys hold.
    IntArray { most: Option<usize> },
}

/// The [`KeyCheck`] of operator class `opclass`, if it has one.
pub fn key_check(env: &CatalogEnv, opclass: Oid) -> Option<KeyCheck> {
    const COMPRESS: i16 = 3;
    env.snapshot().user_opclass(opclass)?;
    let compress = support_proc(env, opclass, COMPRESS)?;
    match env.snapshot().function(compress)?.body.as_str() {
        // Two entries for each of the default 100 ranges, less one.
        "g_int_compress" => Some(KeyCheck::IntArray { most: Some(199) }),
        "g_intbig_compress" => Some(KeyCheck::IntArray { most: None }),
        _ => None,
    }
}

/// The support functions an index of `method` calls whatever the query is. PostgreSQL reports a class
/// without one of them when the index is built.
fn required_procs(method: IndexMethod) -> &'static [i16] {
    match method {
        IndexMethod::Btree | IndexMethod::Hash => &[1],
        IndexMethod::Gist => &[1, 2, 5, 6, 7],
        IndexMethod::SpGist => &[1, 2, 3, 4, 5],
        IndexMethod::Gin => &[2, 3],
        IndexMethod::Brin => &[1, 2, 3, 4],
    }
}

/// XX000 when the user class of key `attno` lacks a support function its method needs
/// (PG `index_getprocinfo`).
pub fn check_support_procs(env: &CatalogEnv, opclass: Oid, method: IndexMethod, attno: usize, index: &str) -> Result<()> {
    if builtin_opclass(opclass).is_some() {
        return Ok(());
    }
    let required: &[i16] = if env
        .snapshot()
        .user_opclass(opclass)
        .is_some_and(|c| vector_am_of(env, c.method).is_some())
    {
        &[1]
    } else {
        required_procs(method)
    };
    match required.iter().find(|n| support_proc(env, opclass, **n).is_none()) {
        Some(n) => Err(PgError::internal(format!("missing support function {n} for attribute {attno} of index \"{index}\""))),
        None => Ok(()),
    }

}

/// The rule of a class made by CREATE OPERATOR CLASS or an extension. A class over an extension type
/// with its own comparison uses the key encoding of that type; any other calls its support functions.
fn user_key_rule(env: &CatalogEnv, opclass: Oid) -> Option<KeyRule> {
    let class = env.snapshot().user_opclass(opclass)?;
    let order = env.type_order(class.input_type);
    match method_of(env, class.method)? {
        IndexMethod::Btree => {
            let compares_as_type = env.snapshot().user_opfamily(class.family)?.procs.iter().any(|p| {
                p.procnum == 1
                    && p.lefttype == class.input_type
                    && p.righttype == class.input_type
                    && env.snapshot().function(p.proc).and_then(|f| contrib::Order::from_symbol(&f.body)) == order
            });
            let encoded = order.is_some_and(|o| o.has_sort_key() && compares_as_type);
            if encoded || equivalent_btree_opclass(env, opclass).is_some() {
                Some(KeyRule::Ordered)
            } else {
                Some(KeyRule::Compared)
            }
        }
        // Only the class knows which values its operator calls equal, so its function hashes them, also
        // for a type whose key encoding has an equality of its own.
        IndexMethod::Hash => Some(KeyRule::HashBy),
        // Every row with a key is read and the operator itself is rechecked.
        IndexMethod::Gist | IndexMethod::SpGist => Some(KeyRule::Scan),
        // The items of a builtin extraction function are those of the builtin class with the same one.
        // Without one, every row with a key is read and rechecked.
        IndexMethod::Gin => {
            const EXTRACT_VALUE: i16 = 2;
            let extract = support_proc(env, opclass, EXTRACT_VALUE)?;
            let family = builtin::ext_rows::AMPROCS.iter().find(|r| r.4 == EXTRACT_VALUE && r.5 == extract).map(|r| r.1);
            // The consistent function decides what the strategy numbers mean: intarray's class shares
            // the array extraction but numbers its operators differently.
            const CONSISTENT: i16 = 4;
            let consistent = support_proc(env, opclass, CONSISTENT);
            family
                .filter(|family| {
                    let builtin = builtin::ext_rows::AMPROCS.iter().find(|r| r.1 == *family && r.4 == CONSISTENT);
                    builtin.is_none_or(|r| consistent == Some(r.5))
                })
                .and_then(|family| builtin_opclass_rows().iter().find(|r| r.method == 2742 && r.family == family))
                .and_then(builtin_key_rule)
                .or(Some(KeyRule::Scan))
        }
        IndexMethod::Brin => {
            let opcinfo = env.internal_symbol(support_proc(env, opclass, 1)?)?;
            matches!(opcinfo, "brin_minmax_opcinfo" | "brin_inclusion_opcinfo").then_some(KeyRule::Scan)
        }
    }
}

/// Whether `opclass` orders its keys by an extension type's own comparison. Such an index is kept up
/// to date and enforces uniqueness, but the planner, which matches btree conditions by operator name,
/// must not search it.
pub fn is_extension_btree(env: &CatalogEnv, opclass: Oid) -> bool {
    env.snapshot().user_opclass(opclass).is_some_and(|c| c.method == IndexMethod::Btree.am_oid())
        && equivalent_btree_opclass(env, opclass).is_none()
        && key_rule(env, opclass) == Some(KeyRule::Ordered)
}

/// 0A000 for a btree key whose entries would not be in the order of its collation: a range of them would
/// miss rows, and a unique index would take values that are equal.
pub fn require_key_order(env: &CatalogEnv, entry_collation: Oid, ty: TypeId) -> Result<()> {
    if holds_split_ties(env, entry_collation, ty.oid) {
        let what = "btree index on citext under a nondeterministic collation";
        return Err(PgError::unimplemented("CAT-13", what));
    }
    Ok(())
}

/// Whether a value of type `oid` under `collation` holds one whose keys tell apart what its order calls
/// equal. The fields of a composite value are each under the collation they were declared with.
fn holds_split_ties(env: &CatalogEnv, collation: Oid, oid: Oid) -> bool {
    let nondeterministic = env.collation_info(collation).is_some_and(|c| !c.deterministic);
    if nondeterministic && keycodec::keys_split_ties(env, oid) {
        return true;
    }
    let base = registry::base_type(env, oid);
    match env.type_info(base) {
        Some(info) if info.is_array() => holds_split_ties(env, collation, info.elem),
        Some(info) if info.is_composite() => env.composite_fields(base).is_some_and(|fields| {
            fields.iter().filter(|f| !f.dropped).any(|f| holds_split_ties(env, f.collation, f.type_id.oid))
        }),
        _ => range::range_subtype_of(env, base).is_some_and(|sub| holds_split_ties(env, collation, sub)),
    }
}

/// The rule for a new index key of type `ty`, or 0A000 when the operator class or the key type has
/// no implementation.
pub fn require_key_rule(env: &CatalogEnv, opclass: Oid, ty: TypeId) -> Result<KeyRule> {
    let missing = || {
        let what = match builtin_opclass(opclass) {
            Some(r) => format!(
                "operator class \"{}\" of access method \"{}\"",
                r.name,
                builtin::ACCESS_METHODS.iter().find(|a| a.oid == r.method).map(|a| a.name).unwrap_or("?")
            ),
            None => match env
                .snapshot()
                .user_opclass(opclass)
                .filter(|c| c.method == IndexMethod::Btree.am_oid())
                .and_then(|c| env.type_order(c.input_type))
            {
                Some(_) => format!("btree index on type {}", pgarbor_types::names::display_name(env, ty.oid)),
                None => "index on a user-defined operator class".to_string(),
            },
        };
        PgError::unimplemented("CAT-13", what)
    };
    let rule = key_rule(env, opclass).ok_or_else(missing)?;
    let stored = match rule {
        KeyRule::Hash | KeyRule::MinMax | KeyRule::MinMaxMulti | KeyRule::Bloom => Some(ty.oid),
        KeyRule::GinArray => {
            let base = pgarbor_types::registry::base_type(env, ty.oid);
            env.type_info(base).map(|i| i.elem).filter(|e| *e != 0)
        }
        // An ordered index is searched by key range.
        KeyRule::Ordered if !keycodec::keys_sort(env, ty.oid) => {
            let what = format!("btree index on type {}", pgarbor_types::names::display_name(env, ty.oid));
            return Err(PgError::unimplemented("CAT-13", what));
        }
        KeyRule::Ordered
        | KeyRule::Compared
        | KeyRule::HashBy
        | KeyRule::Scan
        | KeyRule::GinJsonb
        | KeyRule::GinJsonbPath => return Ok(rule),
        // The key is the tsvector itself; a text column has no default class here, and an explicit
        // class on any other type is refused.
        KeyRule::TsVector => {
            let base = pgarbor_types::registry::base_type(env, ty.oid);
            return if base == pgarbor_types::oids::TSVECTOR { Ok(rule) } else { Err(missing()) };
        }
    };
    match stored {
        Some(oid) if keycodec::can_encode(env, oid) => Ok(rule),
        _ => Err(missing()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builtin_env() -> crate::env::CatalogEnv {
        let snapshot = crate::snapshot::CatalogSnapshot::builtin_only().expect("builtin catalog");
        crate::env::CatalogEnv::with_default_path(snapshot)
    }

    #[test]
    fn reloption_integers_accept_parse_int_spellings() {
        for (text, value) in [("0x46", 70), ("70.4", 70), ("70.5", 70), ("0106", 70), (" 7e1 ", 70), ("-1", -1), ("0", 0)] {
            assert_eq!(parse_reloption_int(text), Some(value), "{text}");
        }
        for text in ["", "abc", "08", "0x", "--1", "1k", "nan", "3000000000"] {
            assert_eq!(parse_reloption_int(text), None, "{text}");
        }
    }

    #[test]
    fn rules_cover_only_implemented_classes() {
        let env = builtin_env();
        // record_image_ops compares bytes: a unique index on it must not merge 1.0 and 1.00 (aggregates).
        assert_eq!(key_rule(&env, 10036), Some(KeyRule::Compared));
        assert_eq!(key_rule(&env, 10064), Some(KeyRule::GinArray));
        assert_eq!(key_rule(&env, 10090), Some(KeyRule::GinJsonb));
        assert_eq!(key_rule(&env, 10091), Some(KeyRule::GinJsonbPath));
        assert_eq!(key_rule(&env, 10073), Some(KeyRule::TsVector));
        assert_eq!(key_rule(&env, 10072), Some(KeyRule::TsVector));
        assert!(KeyRule::TsVector.answers(1));
        assert!(KeyRule::TsVector.answers(2));
        assert_eq!(search_strategy(&env, 10073, 3636), Some(1)); // tsvector @@ tsquery
        for row in builtin_opclass_rows() {
            let rule = key_rule(&env, row.oid);
            match row.method {
                403 if row.name == "record_image_ops" => assert_eq!(rule, Some(KeyRule::Compared)),
                403 => assert_eq!(rule, Some(KeyRule::Ordered)),
                405 => assert_eq!(rule, Some(KeyRule::Hash)),
                783 if row.name == "tsvector_ops" => assert_eq!(rule, Some(KeyRule::TsVector)),
                783 | 4000 => assert_eq!(rule, Some(KeyRule::Scan)),
                3580 if row.name.contains("bloom") => assert_eq!(rule, Some(KeyRule::Bloom), "{}", row.name),
                3580 if row.name.contains("multi") => assert_eq!(rule, Some(KeyRule::MinMaxMulti), "{}", row.name),
                3580 if row.name.contains("inclusion") => assert_eq!(rule, Some(KeyRule::Scan), "{}", row.name),
                3580 => assert_eq!(rule, Some(KeyRule::MinMax), "{}", row.name),
                _ => {}
            }
        }
    }

    #[test]
    fn strategies_come_from_the_operator_family() {
        let env = builtin_env();
        assert_eq!(search_strategy(&env, 10064, 2751), Some(2)); // anyarray @> anyarray
        assert_eq!(search_strategy(&env, 10090, 3246), Some(7)); // jsonb @> jsonb
        assert_eq!(search_strategy(&env, 10064, 96), None); // int4 = int4
    }

    #[test]
    fn options_are_checked_per_method() {
        let one = |m, s: &str| validate_options(m, &[s.to_string()]);
        assert_eq!(one(IndexMethod::Hash, "fillfactor=60").ok(), Some(vec!["fillfactor=60".to_string()]));
        let err = one(IndexMethod::Hash, "fillfactor").err().expect("no value");
        assert_eq!(err.message, "invalid value for integer option \"fillfactor\": true");
        let err = one(IndexMethod::Gin, "gin_pending_list_limit=63").err().expect("bound");
        assert_eq!(err.message, "value 63 out of bounds for option \"gin_pending_list_limit\"");
        assert_eq!(err.detail.as_deref(), Some("Valid values are between \"64\" and \"2147483647\"."));
        let err = one(IndexMethod::Gin, "fillfactor=50").err().expect("unknown");
        assert_eq!(err.message, "unrecognized parameter \"fillfactor\"");
        assert_eq!(one(IndexMethod::Brin, "autosummarize").ok(), Some(vec!["autosummarize=true".to_string()]));
        let err = one(IndexMethod::Gist, "buffering=foo").err().expect("enum");
        assert_eq!(err.message, "invalid value for enum option \"buffering\": foo");
        assert_eq!(int_option(&["pages_per_range=4".to_string()], "pages_per_range", 128), 4);
    }

    #[test]
    fn vector_options_validate_bounds_and_ef_m_ratio() {
        let hnsw = |opts: &[&str]| {
            validate_vector_options(VectorAm::Hnsw, &opts.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        let ivf = |opts: &[&str]| {
            validate_vector_options(VectorAm::Ivfflat, &opts.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(hnsw(&["m=8", "ef_construction=32"]).unwrap(), vec!["m=8", "ef_construction=32"]);
        assert_eq!(hnsw(&["m=2", "ef_construction=4"]).unwrap(), vec!["m=2", "ef_construction=4"]);
        assert_eq!(hnsw(&["m=1"]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(hnsw(&["m=101", "ef_construction=300"]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(hnsw(&["ef_construction=3"]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(hnsw(&["ef_construction=1001"]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        let ratio = hnsw(&["m=20", "ef_construction=32"]).unwrap_err();
        assert_eq!(ratio.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(ratio.message, "ef_construction must be greater than or equal to 2 * m");
        assert_eq!(hnsw(&["m=40"]).unwrap_err().message, "ef_construction must be greater than or equal to 2 * m");
        assert_eq!(hnsw(&["lists=4"]).unwrap_err().message, "unrecognized parameter \"lists\"");
        assert_eq!(ivf(&["lists=4"]).unwrap(), vec!["lists=4"]);
        assert_eq!(ivf(&["lists=0"]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(ivf(&["lists=32769"]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(ivf(&["m=16"]).unwrap_err().message, "unrecognized parameter \"m\"");
    }

    #[test]
    fn sql_language_handler_cannot_spoof_index_am() {
        let mut data = crate::data::CatalogData::default();
        data.insert(crate::model::CatalogObject::Namespace(crate::model::Namespace { oid: 2200, name: "public".into(), owner: 10, acl: None }));
        for (oid, name, body, language, probin) in [
            (50001, "fake_bt", "bthandler", builtin::LANG_SQL, None),
            (50002, "fake_bl", "blhandler", builtin::LANG_SQL, None),
            (50003, "fake_c_bt", "bthandler", builtin::LANG_C, Some("$libdir/tablefunc".into())),
            (50004, "fake_c_bl", "blhandler", builtin::LANG_C, Some("$libdir/tablefunc".into())),
        ] {
            data.insert(crate::model::CatalogObject::Function(crate::model::Function {
                probin, oid, name: name.into(), namespace: 2200, owner: 10,
                kind: crate::model::FuncKind::Function, language,
                args: Vec::new(), ret: 2278, retset: false,
                volatility: crate::model::FuncVolatility::Volatile,
                strict: false, security_definer: false, leakproof: false, parallel: b'u',
                cost: 100.0, rows: 0.0, body: body.into(), sql_body: None,
                extensions: Vec::new(), config: Vec::new(), acl: None,
                depends_on: Vec::new(), support: 0,
            }));
        }
        for (oid, name, handler) in [
            (50010, "spoof_bt", 50001), (50011, "spoof_bl", 50002),
            (50012, "spoof_c_bt", 50003), (50013, "spoof_c_bl", 50004),
        ] {
            data.ext.insert(oid, crate::model::ExtObject::AccessMethod(crate::model::AccessMethod {
                oid, name: name.into(), index: true, handler,
            }));
        }
        let snap = crate::snapshot::CatalogSnapshot::build(crate::persist::CatalogVersion::ZERO, data).unwrap();
        let env = crate::env::CatalogEnv::with_default_path(snap);
        assert_eq!(method_of(&env, 50010), None);
        assert!(!is_bloom_am(&env, 50011));
        assert_eq!(method_of(&env, 50012), None);
        assert!(!is_bloom_am(&env, 50013));
        assert_eq!(vector_am_of(&env, 50012), None);
    }
}
