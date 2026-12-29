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
use crate::errors;
use crate::model::IndexMethod;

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
        .or_else(|| env.snapshot().function(user.handler).map(|f| f.body.as_str()))?;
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
        .or_else(|| env.snapshot().function(user.handler).map(|f| f.body.as_str()))
        == Some("blhandler")
}

/// Which `pgvector` index access method `am` represents, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorAm {
    Hnsw,
    Ivfflat,
}

impl VectorAm {
    /// SQL access method name (`hnsw` or `ivfflat`).
    pub fn name(self) -> &'static str {
        match self {
            VectorAm::Hnsw => "hnsw",
            VectorAm::Ivfflat => "ivfflat",
        }
    }
}

/// Distance metric of a `pgvector` operator class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorMetric {
    L2,
    Cosine,
    InnerProduct,
    L1,
    Hamming,
    Jaccard,
}

impl VectorMetric {
    /// Whether this metric operates on binary-quantized `bit` strings (`<~>`, `<%>`).
    pub fn is_bit(self) -> bool {
        matches!(self, VectorMetric::Hamming | VectorMetric::Jaccard)
    }
}

/// Return the [`VectorAm`] implemented by access method `am`, if it is `hnsw` or `ivfflat`.
pub fn vector_am_of(env: &CatalogEnv, am: Oid) -> Option<VectorAm> {
    let user = env.snapshot().user_access_methods().into_iter().find(|a| a.oid == am && a.index)?;
    let sym = env.snapshot().function(user.handler).map(|f| f.body.as_str())?;
    match sym {
        "hnswhandler" => Some(VectorAm::Hnsw),
        "ivfflathandler" => Some(VectorAm::Ivfflat),
        _ => None,
    }
}

/// Determine the [`VectorMetric`] of a `pgvector` operator class from its ORDER BY operator (strategy 1).
pub fn vector_metric_of(env: &CatalogEnv, opclass: Oid) -> Option<VectorMetric> {
    let class = env.snapshot().user_opclass(opclass)?;
    vector_am_of(env, class.method)?;
    let family = opclass_family(env, opclass)?;
    let op_oid = env
        .family_operators(family)
        .into_iter()
        .find(|o| o.purpose == b'o' && o.strategy == 1)
        .map(|o| o.operator)?;
    let op_info = env.operator_info(op_oid)?;
    match op_info.name.as_str() {
        "<->" => Some(VectorMetric::L2),
        "<=>" => Some(VectorMetric::Cosine),
        "<#>" => Some(VectorMetric::InnerProduct),
        "<+>" => Some(VectorMetric::L1),
        "<~>" => Some(VectorMetric::Hamming),
        "<%>" => Some(VectorMetric::Jaccard),
        _ => None,
    }
}

/// Validate individual `WITH (...)` options for `pgvector` `hnsw` / `ivfflat` indexes without
/// enforcing the cross-option `ef_construction >= 2 * m` invariant (used for partial `ALTER INDEX SET`).
pub fn validate_vector_option_values(am: VectorAm, opts: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::with_capacity(opts.len());
    let mut seen: Vec<&str> = Vec::with_capacity(opts.len());
    if let Some((namespace, _)) = opts.iter().find_map(|o| split_option(o).0.split_once('.')) {
        return Err(errors::unrecognized_parameter_namespace(namespace));
    }
    for raw in opts {
        let (name, value) = split_option(raw);
        if seen.contains(&name) {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("parameter \"{name}\" specified more than once"),
            ));
        }
        match (am, name) {
            (VectorAm::Hnsw, "quantization") => {
                let v = value.unwrap_or("").trim().to_ascii_lowercase();
                if !matches!(v.as_str(), "none" | "sq8") {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("invalid value for enum option \"quantization\": \"{v}\" (expected \"none\" or \"sq8\")"),
                    ));
                }
                seen.push(name);
                out.push(format!("{name}={v}"));
                continue;
            }
            (VectorAm::Hnsw, "rerank") => {
                let v = value.unwrap_or("true").trim().to_ascii_lowercase();
                let norm = match v.as_str() {
                    "on" | "true" | "t" | "yes" | "y" | "1" => "on",
                    "off" | "false" | "f" | "no" | "n" | "0" => "off",
                    _ => return Err(bad_value("boolean", name, &v)),
                };
                seen.push(name);
                out.push(format!("{name}={norm}"));
                continue;
            }
            _ => {}
        }
        let (min, max) = match (am, name) {
            (VectorAm::Hnsw, "m") => (2i64, 100i64),
            (VectorAm::Hnsw, "ef_construction") => (4i64, 1000i64),
            (VectorAm::Hnsw, "rerank_k_mult") => (1i64, 64i64),
            (VectorAm::Hnsw, "node_cache_mb") => (1i64, 4096i64),
            (VectorAm::Ivfflat, "lists") => (1i64, 32_768i64),
            _ => return Err(errors::unrecognized_parameter(name)),
        };
        seen.push(name);
        let v = value.unwrap_or("true");
        let n = i64::from(parse_reloption_int(v).ok_or_else(|| bad_value("integer", name, v))?);
        if !(min..=max).contains(&n) {
            return Err(errors::option_out_of_bounds(v, name, &min.to_string(), &max.to_string()));
        }
        out.push(format!("{name}={v}"));
    }
    Ok(out)
}

/// Validate full `WITH (...)` options for `pgvector` `hnsw` / `ivfflat` indexes, including the
/// pgvector 0.8 invariant `ef_construction >= 2 * m` (with defaults `m = 16`, `ef_construction = 64`).
pub fn validate_vector_options(am: VectorAm, opts: &[String]) -> Result<Vec<String>> {
    let out = validate_vector_option_values(am, opts)?;
    if am == VectorAm::Hnsw {
        let m = int_option(&out, "m", 16);
        let ef_construction = int_option(&out, "ef_construction", 64);
        if ef_construction < 2 * m {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "ef_construction must be greater than or equal to 2 * m",
            ));
        }
    }
    Ok(out)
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

/// A parameter of an operator class (its `options` support function).
enum OpclassParam {
    Int(i64, i64),
    Real(f64, f64),
}

/// The parameters the operator classes of a rule declare.
fn opclass_params(rule: Option<KeyRule>) -> &'static [(&'static str, OpclassParam)] {
    match rule {
        Some(KeyRule::MinMaxMulti) => &[("values_per_range", OpclassParam::Int(8, 256))],
        Some(KeyRule::Bloom) => &[
            ("n_distinct_per_range", OpclassParam::Real(-1.0, 2147483647.0)),
            ("false_positive_rate", OpclassParam::Real(0.0001, 0.25)),
        ],
        _ => &[],
    }
}

/// The value of parameter `name` among stored `name=value` options.
pub fn opclass_real(options: &[String], name: &str) -> Option<f64> {
    options.iter().find_map(|o| match split_option(o) {
        (n, Some(v)) if n == name => v.trim().parse().ok(),
        _ => None,
    })
}

/// Check `name=value` parameters given to operator class `opclass` (PG `index_opclass_options`); returns
/// them as they are stored.
pub fn validate_opclass_options(env: &CatalogEnv, opclass: Oid, raw: &[(String, String)]) -> Result<Vec<(String, String)>> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let invalid = |m: String| PgError::new(SqlState::INVALID_PARAMETER_VALUE, m);
    let params = opclass_params(builtin_opclass(opclass).and_then(builtin_key_rule));
    if params.is_empty() {
        let name = builtin_opclass(opclass)
            .map(|r| r.name.to_string())
            .or_else(|| env.snapshot().user_opclass(opclass).map(|c| c.name.clone()))
            .ok_or_else(|| PgError::internal(format!("cache lookup failed for opclass {opclass}")))?;
        return Err(invalid(format!("operator class {name} has no options")));
    }
    let mut seen: Vec<&str> = Vec::new();
    for option in raw {
        let (name, value) = (option.0.as_str(), option.1.as_str());
        let Some((_, param)) = params.iter().find(|(n, _)| *n == name) else {
            return Err(invalid(format!("unrecognized parameter \"{name}\"")));
        };
        if seen.contains(&name) {
            return Err(invalid(format!("parameter \"{name}\" specified more than once")));
        }
        seen.push(name);
        let out_of_bounds = |min: String, max: String| {
            invalid(format!("value {value} out of bounds for option \"{name}\""))
                .with_detail(format!("Valid values are between \"{min}\" and \"{max}\"."))
        };
        match *param {
            OpclassParam::Int(min, max) => {
                let v = parse_reloption_int(value)
                    .ok_or_else(|| invalid(format!("invalid value for integer option \"{name}\": {value}")))?;
                if !(min..=max).contains(&i64::from(v)) {
                    return Err(out_of_bounds(min.to_string(), max.to_string()));
                }
            }
            OpclassParam::Real(min, max) => {
                let v: f64 = value.trim().parse().ok().filter(|v: &f64| !v.is_nan()).ok_or_else(|| {
                    invalid(format!("invalid value for floating point option \"{name}\": {value}"))
                })?;
                if v < min || v > max {
                    return Err(out_of_bounds(format!("{min:.6}"), format!("{max:.6}")));
                }
            }
        }
    }
    Ok(raw.to_vec())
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

/// Strategy of `operator` in the operator family of `opclass` for a search (`amoppurpose = 's'`).
pub fn search_strategy(env: &CatalogEnv, opclass: Oid, operator: Oid) -> Option<i16> {
    let family = opclass_family(env, opclass)?;
    if let Some(f) = env.snapshot().user_opfamily(family) {
        return f.operators.iter().find(|o| o.operator == operator && o.purpose == b's').map(|o| o.strategy);
    }
    builtin::ext_rows::AMOPS.iter().find(|r| r.1 == family && r.6 == operator && r.5 == b's').map(|r| r.4)
}

/// Strategy of `operator` in the operator family of `opclass` for `ORDER BY key OP value` (`amoppurpose = 'o'`).
pub fn distance_strategy(env: &CatalogEnv, opclass: Oid, operator: Oid) -> Option<i16> {
    let family = opclass_family(env, opclass)?;
    env.family_operators(family).iter().find(|o| o.operator == operator && o.purpose == b'o').map(|o| o.strategy)
}

const GIST_COMPRESS: i16 = 3;
const GIST_FETCH: i16 = 9;
const SPGIST_CONFIG: i16 = 1;

/// Whether an index of `method` has the values of the column at `position` (from 1) in its entries (`amcanreturn`).
/// `opclass` is `None` for an INCLUDE column. The answer is `None` for such a column of a GiST index, whose method
/// does not know it.
pub fn returnable(env: &CatalogEnv, method: IndexMethod, position: usize, opclass: Option<Oid>) -> Option<bool> {
    match method {
        IndexMethod::Btree => Some(true),
        IndexMethod::Gist => opclass.map(|class| {
            support_proc(env, class, GIST_FETCH).is_some() || support_proc(env, class, GIST_COMPRESS).is_none()
        }),
        // PG `spgcanreturn`: INCLUDE columns always, the key when its leaf values are not lossy.
        IndexMethod::SpGist => Some(match opclass.filter(|_| position == 1) {
            Some(class) => support_proc(env, class, SPGIST_CONFIG)
                .and_then(|config| env.internal_symbol(config))
                .is_some_and(|config| config != "spg_bbox_quad_config"),
            None => true,
        }),
        IndexMethod::Hash | IndexMethod::Gin | IndexMethod::Brin => Some(false),
    }
}

/// Strategy of the built-in operator `op` in the built-in btree operator families.
pub fn btree_strategy(op: Oid) -> Option<i16> {
    let btree = IndexMethod::Btree.am_oid();
    builtin::ext_rows::AMOPS.iter().find(|r| r.7 == btree && r.6 == op && r.5 == b's').map(|r| r.4)
}

/// The built-in btree operator families that hold `op` as a search operator, each with its strategy there.
pub fn btree_interpretations(op: Oid) -> impl Iterator<Item = (Oid, i16)> {
    let btree = IndexMethod::Btree.am_oid();
    builtin::ext_rows::AMOPS.iter().filter(move |r| r.7 == btree && r.6 == op && r.5 == b's').map(|r| (r.1, r.4))
}

/// The member of `strategy` that stands beside the built-in btree operator `op`: same family, same
/// operand types (PG `get_opfamily_member`).
pub fn btree_sibling(op: Oid, strategy: i16) -> Option<Oid> {
    let btree = IndexMethod::Btree.am_oid();
    let member = builtin::ext_rows::AMOPS.iter().find(|r| r.7 == btree && r.6 == op && r.5 == b's')?;
    builtin::ext_rows::AMOPS
        .iter()
        .find(|r| r.7 == btree && r.5 == b's' && (r.1, r.2, r.3) == (member.1, member.2, member.3) && r.4 == strategy)
        .map(|r| r.6)
}

/// Whether `op` can order rows (PG `get_ordering_op_properties`): the direction it sorts in, true for
/// descending, when it is the `<` or `>` member of a btree operator family.
pub fn ordering_operator(env: &CatalogEnv, op: Oid) -> Option<bool> {
    const LESS: i16 = 1;
    const GREATER: i16 = 5;
    let btree = IndexMethod::Btree.am_oid();
    let builtin = builtin::ext_rows::AMOPS.iter().filter(|r| r.7 == btree && r.6 == op && r.5 == b's' && r.2 == r.3).map(|r| r.4);
    let families = env.snapshot().user_opfamilies().filter(|f| f.method == btree);
    let user = families.flat_map(|f| &f.operators).filter(|o| o.operator == op && o.purpose == b's' && o.lefttype == o.righttype);
    builtin.chain(user.map(|o| o.strategy)).find_map(|strategy| match strategy {
        LESS => Some(false),
        GREATER => Some(true),
        _ => None,
    })
}

/// The `<` (`>` when `descending`) that sorts `type_oid` when its default btree operator class is a user
/// class with an order of its own; `None` when the builtin order of the type applies.
pub fn user_sort_operator(env: &CatalogEnv, type_oid: Oid, descending: bool) -> Option<Oid> {
    env.snapshot().user_opclasses().next()?;
    let class = default_opclass(env, type_oid, IndexMethod::Btree)?;
    if key_rule(env, class) != Some(KeyRule::Compared) {
        return None;
    }
    strategy_operator(env, class, if descending { 5 } else { 1 })
}

/// `opcfamily` of a builtin or user operator class.
pub fn opclass_family(env: &CatalogEnv, opclass: Oid) -> Option<Oid> {
    builtin_opclass(opclass)
        .map(|c| c.family)
        .or_else(|| env.snapshot().user_opclass(opclass).map(|c| c.family))
}

/// The `=` that belongs with the user ordering operator `op`: the equality member for the same operand
/// types in a btree family that orders by `op` (PG `make_row_comparison_op`).
pub fn row_equality_operator(env: &CatalogEnv, op: Oid) -> Option<Oid> {
    const EQUAL: i16 = 3;
    env.snapshot().user_opfamilies().filter(|f| f.method == IndexMethod::Btree.am_oid()).find_map(|f| {
        let member = f.operators.iter().find(|o| o.operator == op && o.purpose == b's' && o.strategy != EQUAL)?;
        f.operators
            .iter()
            .find(|o| o.strategy == EQUAL && o.lefttype == member.lefttype && o.righttype == member.righttype)
            .map(|o| o.operator)
    })
}

/// `opcintype` of a builtin or user operator class.
pub fn opclass_input_type(env: &CatalogEnv, opclass: Oid) -> Option<Oid> {
    builtin_opclass(opclass)
        .map(|c| c.input_type)
        .or_else(|| env.snapshot().user_opclass(opclass).map(|c| c.input_type))
}

/// The type whose encoding orders and matches the keys of an index column. PostgreSQL compares by the
/// operator class, so `bpchar_ops` on a text column keys the values as bpchar does (trailing spaces
/// ignored), and `text_ops` on a bpchar column keeps them. Both types hold the same `Datum::Text`.
pub fn key_encoding_type(env: &CatalogEnv, column: TypeId, opclass: Oid) -> TypeId {
    use pgarbor_types::oids;
    let text_like = |oid: Oid| matches!(oid, oids::TEXT | oids::VARCHAR | oids::BPCHAR);
    let base = pgarbor_types::registry::base_type(env, column.oid);
    match opclass_input_type(env, opclass) {
        Some(input) if input != base && text_like(input) && text_like(base) => TypeId::of(input),
        _ => column,
    }
}

/// The operator of `strategy` over the input type of `opclass` (PG `get_opfamily_member`).
pub fn strategy_operator(env: &CatalogEnv, opclass: Oid, strategy: i16) -> Option<Oid> {
    let input = opclass_input_type(env, opclass)?;
    env.family_operators(opclass_family(env, opclass)?)
        .into_iter()
        .find(|o| o.lefttype == input && o.righttype == input && o.strategy == strategy && o.purpose == b's')
        .map(|o| o.operator)
}

/// What a temporal key asks of an operator class (PG `CompareType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compare {
    Equal,
    Overlap,
    ContainedBy,
}

/// PG `GetOperatorFromCompareType` for a GiST operator class over its input type.
pub fn compare_operator(env: &CatalogEnv, opclass: Oid, compare: Compare) -> Result<Oid> {
    // The function that translates a comparison into a strategy is registered for the type "any".
    const TRANSLATE_CMPTYPE: i16 = 12;
    const ANY: Oid = 2276;
    let (number, strategy, what) = match compare {
        Compare::Equal => (3, 18, "an equality"),
        Compare::Overlap => (7, 3, "an overlaps"),
        Compare::ContainedBy => (8, 8, "a contained-by"),
    };
    let procs = opclass_family(env, opclass).map(|f| env.family_procs(f)).unwrap_or_default();
    let translate = procs.iter().find(|p| p.lefttype == ANY && p.righttype == ANY && p.procnum == TRANSLATE_CMPTYPE);
    let translates = translate.is_some();
    // The function of `btree_gist` answers with btree strategy numbers, and only for what btree can compare.
    let of_btree = translate.is_some_and(|p| {
        env.snapshot().function(p.proc).is_some_and(|f| f.name == "gist_translate_cmptype_btree")
    });
    let strategy = match (of_btree, compare) {
        (false, _) => Some(strategy),
        (true, Compare::Equal) => Some(3),
        (true, _) => None,
    };
    let operator = strategy.filter(|_| translates).and_then(|strategy| strategy_operator(env, opclass, strategy));
    if let Some(operator) = operator {
        return Ok(operator);
    }
    let input = opclass_input_type(env, opclass).unwrap_or(0);
    let ty = env.type_info(input).map_or_else(|| input.to_string(), |t| t.name.to_string());
    let family = opclass_family(env, opclass).and_then(|f| env.opfamily_info(f)).map_or_else(|| "?".to_string(), |f| f.name);
    let detail = match translates {
        true => format!("There is no suitable operator in operator family \"{family}\" for access method \"gist\"."),
        false => format!(
            "Could not translate compare type {number} for operator family \"{family}\" of access method \"gist\"."
        ),
    };
    Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("could not identify {what} operator for type {ty}")).with_detail(detail))
}

/// The equality operator of a btree or hash operator class over its input type
/// (PG `get_opfamily_member_for_cmptype` with `COMPARE_EQ`).
pub fn equality_operator(env: &CatalogEnv, opclass: Oid) -> Option<Oid> {
    let am = match builtin_opclass(opclass) {
        Some(c) => c.method,
        None => env.snapshot().user_opclass(opclass)?.method,
    };
    let strategy = match method_of(env, am)? {
        IndexMethod::Btree => 3,
        IndexMethod::Hash => 1,
        _ => return None,
    };
    strategy_operator(env, opclass, strategy)
}

// ---------------------------------------------------------------------------------- reloptions

/// Value domain of a storage parameter (`reloptions.c`).
#[derive(Clone, Copy, Debug, PartialEq)]
enum OptKind {
    Bool,
    Int { min: i64, max: i64 },
    Real { min: f64, max: f64 },
    Enum(&'static [&'static str], &'static str),
}

const FILLFACTOR: OptKind = OptKind::Int { min: 10, max: 100 };

fn option_kind(method: IndexMethod, name: &str) -> Option<OptKind> {
    let kind = match (method, name) {
        (IndexMethod::Btree | IndexMethod::Hash | IndexMethod::Gist | IndexMethod::SpGist, "fillfactor") => FILLFACTOR,
        (IndexMethod::Btree, "deduplicate_items") => OptKind::Bool,
        (IndexMethod::Btree, "vacuum_cleanup_index_scale_factor") => OptKind::Real { min: 0.0, max: 1e10 },
        (IndexMethod::Gist, "buffering") => {
            OptKind::Enum(&["on", "off", "auto"], "Valid values are \"on\", \"off\", and \"auto\".")
        }
        (IndexMethod::Gin, "fastupdate") => OptKind::Bool,
        (IndexMethod::Gin, "gin_pending_list_limit") => OptKind::Int { min: 64, max: i32::MAX as i64 },
        (IndexMethod::Brin, "pages_per_range") => OptKind::Int { min: 1, max: 131_072 },
        (IndexMethod::Brin, "autosummarize") => OptKind::Bool,
        _ => return None,
    };
    Some(kind)
}

/// `name=value` -> (name, value); a bare name has no value.
pub fn split_option(raw: &str) -> (&str, Option<&str>) {
    match raw.split_once('=') {
        Some((n, v)) => (n.trim(), Some(v.trim())),
        None => (raw.trim(), None),
    }
}

/// PG `parse_bool` (case-insensitive; accepts the usual spellings and unambiguous prefixes).
pub fn parse_bool_option(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "t" | "true" | "tr" | "tru" | "y" | "ye" | "yes" | "on" | "1" => Some(true),
        "f" | "false" | "fa" | "fal" | "fals" | "n" | "no" | "of" | "off" | "0" => Some(false),
        _ => None,
    }
}

fn bad_value(kind: &str, name: &str, v: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for {kind} option \"{name}\": {v}"))
}

/// PG `index_reloptions`: check the storage parameters of an index and return them as `name=value`
/// with the value text as written (`off` stays `off`). A bare name means `true`.
pub fn validate_options(method: IndexMethod, opts: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::with_capacity(opts.len());
    let mut seen: Vec<&str> = Vec::with_capacity(opts.len());
    // No parameter of an index is in a namespace, not even in `toast`.
    if let Some((namespace, _)) = opts.iter().find_map(|o| split_option(o).0.split_once('.')) {
        return Err(errors::unrecognized_parameter_namespace(namespace));
    }
    for raw in opts {
        let (name, value) = split_option(raw);
        let kind = option_kind(method, name).ok_or_else(|| errors::unrecognized_parameter(name))?;
        if seen.contains(&name) {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("parameter \"{name}\" specified more than once"),
            ));
        }
        seen.push(name);
        let v = value.unwrap_or("true");
        match kind {
            OptKind::Bool => {
                parse_bool_option(v).ok_or_else(|| bad_value("boolean", name, v))?;
            }
            OptKind::Int { min, max } => {
                let n = i64::from(parse_reloption_int(v).ok_or_else(|| bad_value("integer", name, v))?);
                if !(min..=max).contains(&n) {
                    return Err(errors::option_out_of_bounds(v, name, &min.to_string(), &max.to_string()));
                }
            }
            OptKind::Real { min, max } => {
                let x = v.parse::<f64>().ok().filter(|x| x.is_finite());
                let x = x.ok_or_else(|| bad_value("floating point", name, v))?;
                if !(min..=max).contains(&x) {
                    return Err(errors::option_out_of_bounds(v, name, &format!("{min:.6}"), &format!("{max:.6}")));
                }
            }
            OptKind::Enum(values, detail) => {
                if !values.iter().any(|x| x.eq_ignore_ascii_case(v)) {
                    return Err(bad_value("enum", name, v).with_detail(detail));
                }
            }
        }
        out.push(format!("{name}={v}"));
    }
    Ok(out)
}

/// The value of an integer storage parameter (PG `parse_int` without units): decimal, `0x` hexadecimal
/// or leading-zero octal, or a fraction/exponent spelling rounded half to even. `None` when the text is
/// not a number or does not fit an `integer`.
pub fn parse_reloption_int(s: &str) -> Option<i32> {
    let t = s.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b');
    let (negative, body) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let (radix, digits) = match body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        Some(hex) => (16, hex),
        None if body.len() > 1 && body.starts_with('0') => (8, &body[1..]),
        None => (10, body),
    };
    if !digits.is_empty() && digits.chars().all(|c| c.is_digit(radix)) {
        let n = i64::from_str_radix(digits, radix).ok()?;
        return i32::try_from(if negative { -n } else { n }).ok();
    }
    if !t.contains(['.', 'e', 'E']) || !body.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
        return None;
    }
    let f = t.parse::<f64>().ok()?.round_ties_even();
    (f >= f64::from(i32::MIN) && f <= f64::from(i32::MAX)).then_some(f as i32)
}

/// Boolean storage parameter `name` of an index, `default` when it is not set.
pub fn bool_option(opts: &[String], name: &str, default: bool) -> bool {
    opts.iter()
        .find_map(|o| match split_option(o) {
            (n, v) if n == name => parse_bool_option(v.unwrap_or("true")),
            _ => None,
        })
        .unwrap_or(default)
}

/// Integer storage parameter `name` of an index, `default` when it is not set.
pub fn int_option(opts: &[String], name: &str, default: i64) -> i64 {
    opts.iter()
        .find_map(|o| match split_option(o) {
            (n, Some(v)) if n == name => parse_reloption_int(v).map(i64::from),
            _ => None,
        })
        .unwrap_or(default)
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
}
