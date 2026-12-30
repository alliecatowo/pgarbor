//! Evaluation contexts: the ONLY way type code reaches catalog state, session state, clocks,
//! randomness or engine services. pgarbor-types never depends on pgarbor-catalog; instead the
//! catalog implements `TypeEnv` and the session/executor implements `SessionContext`.
//!
//! - `TypeEnv`: type metadata (builtins + user enums/domains/composites), reg* name lookups.
//!   Needed at bind time (resolution, casts) and at run time (I/O, comparison of enums/records).
//! - `SessionContext`: impure run-time services (now(), random(), notices, external functions).
//! - `IoConfig`: the output-affecting GUCs (DateStyle, IntervalStyle, TimeZone, extra_float_digits,
//!   bytea_output). `IoConfig::default()` is the pinned oracle configuration (ARCHITECTURE §0.6).
//! - `IoCtx` / `FuncCtx`: cheap borrowed bundles passed to I/O and function implementations.
//!
//! CONTRACT: all items in this file are frozen (v1).
use crate::catalog_data::{BuiltinCast, BuiltinProc, Volatility};
use crate::datum::{Datum, TypeId};
use crate::func::SetIter;
use crate::range::{self, RangeInfo};
use crate::registry::TypeInfo;
use pgarbor_common::{Oid, PgError, Result};
use std::cell::{Cell, RefCell};
use std::sync::Arc;

/// One label of an enum type (`pg_enum` row).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct EnumLabel {
    /// pg_enum row OID.
    pub oid: Oid,
    pub label: String,
    /// `enumsortorder`: labels compare by this value, not by OID or text.
    pub sort_order: f32,
}

/// One attribute of a composite type (in attnum order, dropped columns included and flagged).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct CompositeField {
    pub name: String,
    pub type_id: TypeId,
    pub dropped: bool,
    /// The collation the attribute was declared with (`attcollation`), 0 for none.
    pub collation: Oid,
}

/// What [`TypeEnv::row_version`] knows about a composite type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowTypeVersion {
    /// Number of attributes, dropped ones included.
    pub natts: usize,
    /// Version of the attribute asked for, or of the last one when there are fewer.
    pub version: u64,
}

/// Which reg* namespace a name lookup targets.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RegKind {
    /// regclass: relation name (search_path aware, may be schema-qualified, may be quoted).
    Class,
    /// regtype: type name in SQL syntax (`integer`, `character varying`, `public.mytype`).
    Type,
    /// regproc: function name only (must be unique).
    Proc,
    /// regprocedure: `name(argtypes)`.
    Procedure,
    /// regoper: operator name (must be unique).
    Oper,
    /// regoperator: `+(integer,integer)`.
    Operator,
    Namespace,
    Role,
    Collation,
    Config,
    Dictionary,
}

/// Type metadata provider. Implemented by `registry::BuiltinTypeEnv` (builtins only) and by
/// pgarbor-catalog's snapshot (builtins + user types). All methods must be cheap and pure.
// CONTRACT
pub trait TypeEnv {
    /// The type whose modifiers `oid` takes and prints: itself, unless it is a user base type that was
    /// declared with another type's `typmod_in` and `typmod_out`.
    fn typmod_like(&self, oid: Oid) -> Oid {
        oid
    }

    /// How text values compare. A new method of this trait must also be forwarded by
    /// `text::collate::CollatedEnv`, the implementation that answers otherwise.
    fn text_order(&self) -> crate::text::collate::TextOrder<'_> {
        crate::text::collate::TextOrder::CodePoint
    }
    /// The collation `oid`, or None when it orders text by code point.
    fn open_collation(&self, _oid: Oid) -> Result<Option<Arc<crate::text::collate::TextCollation>>> {
        Ok(None)
    }
    /// Encoding and default collation of the session's database.
    fn database_text(&self) -> crate::text::locale::DatabaseText {
        crate::text::locale::DatabaseText::default()
    }
    /// The name of collation `oid` as `regcollationout` prints it (quoted, schema-qualified when not visible),
    /// or None when there is no such collation.
    fn collation_name(&self, _oid: Oid) -> Option<String> {
        None
    }
    /// How the user-defined collation `oid` classifies characters.
    fn collation_ctype(&self, _oid: Oid) -> crate::text::locale::Ctype {
        crate::text::locale::Ctype::Unicode
    }
    /// Registry that names the column types of anonymous records (`anon_record`). A session's
    /// environments share their own.
    fn record_shapes(&self) -> &crate::anon_record::RecordShapes {
        crate::anon_record::RecordShapes::process()
    }
    /// Metadata for a type OID (base, array, enum, domain, composite, pseudo), or None if unknown.
    fn type_info(&self, oid: Oid) -> Option<TypeInfo>;
    /// How values of an extension's base type compare (the comparison function of its default btree
    /// operator class), or None when it has none or the type is not an extension's.
    fn type_order(&self, _oid: Oid) -> Option<crate::contrib::Order> {
        None
    }
    /// Resolve a type by its catalog `typname` (NOT SQL aliases; see `crate::names` for those),
    /// optionally schema-qualified. Unqualified names follow the session search_path
    /// (pg_catalog implicitly first). Returns None if not found.
    fn type_by_name(&self, schema: Option<&str>, typname: &str) -> Option<Oid>;
    /// [`type_by_name`](Self::type_by_name) that reports a broken lookup as an error, such as an
    /// explicit schema that does not exist (PG `LookupExplicitNamespace`, 3F000). A plain miss is `Ok(None)`.
    fn type_by_name_checked(&self, schema: Option<&str>, typname: &str) -> Result<Option<Oid>> {
        Ok(self.type_by_name(schema, typname))
    }
    /// Enum labels in `enumsortorder` order, or None if `oid` is not an enum type.
    fn enum_labels(&self, _oid: Oid) -> Option<Arc<[EnumLabel]>> {
        None
    }
    /// Whether `label_oid` was added to the already existing enum `enum_oid` by the current,
    /// uncommitted transaction (PG `EnumValueIsUncommitted`); such a label must not be used yet.
    fn enum_label_is_uncommitted(&self, _enum_oid: Oid, _label_oid: Oid) -> bool {
        false
    }
    /// Attributes of a composite type (by the composite TYPE oid), or None.
    fn composite_fields(&self, _type_oid: Oid) -> Option<Arc<[CompositeField]>> {
        None
    }
    /// Version of attribute `attnum` of composite type `type_oid`, or `None` for another type. Values are
    /// made and checked with it, so it should not build [`Self::composite_fields`].
    fn row_version(&self, type_oid: Oid, _attnum: usize) -> Option<RowTypeVersion> {
        let fields = self.composite_fields(type_oid)?;
        Some(RowTypeVersion { natts: fields.len(), version: 0 })
    }
    /// Whether the table of row type `child` inherits, directly or not, from the table of row type
    /// `parent` (PG `typeInheritsFrom`).
    fn rowtype_inherits(&self, _child: Oid, _parent: Oid) -> bool {
        false
    }
    /// `pg_range` row of a range type, or None if `oid` is not a range type.
    fn range_info(&self, oid: Oid) -> Option<RangeInfo> {
        range::builtin_range_info(oid)
    }
    /// The range type whose multirange type is `oid`, or None if `oid` is not a multirange type.
    fn range_of_multirange(&self, oid: Oid) -> Option<Oid> {
        range::builtin_range_of_multirange(oid)
    }
    /// User-defined (`CREATE CAST`) casts; builtin pg_cast rows are consulted separately.
    fn user_cast(&self, _source: Oid, _target: Oid) -> Option<BuiltinCast> {
        None
    }
    /// Argument count (1 to 3) and volatility of the user function `func` behind a user cast.
    fn user_cast_function(&self, _func: Oid) -> Option<(u8, Volatility)> {
        None
    }
    /// Resolve a reg* input name (`'pg_class'::regclass`). `Ok(None)` = not found (the caller raises
    /// the PG error, e.g. 42P01 `relation "x" does not exist`). The default resolves nothing.
    fn reg_lookup(&self, _kind: RegKind, _name: &str) -> Result<Option<Oid>> {
        Ok(None)
    }
    /// Display name for a reg* output (`'1259'::regclass` → `pg_class`), quoted/qualified as PG
    /// would print it, or None if the OID does not exist (output then prints the bare number).
    fn reg_name(&self, _kind: RegKind, _oid: Oid) -> Option<String> {
        None
    }
    /// Whether `reg*` output writes the OID rather than the object's name, so that a value read
    /// back as input still denotes the same object after a rename.
    fn reg_as_oid(&self) -> bool {
        false
    }
    /// Whether `aclitem` input reads the role OIDs written under [`TypeEnv::reg_as_oid`]. SQL from
    /// users names roles.
    fn reads_role_oids(&self) -> bool {
        false
    }
    /// Whether this env knows every role, so that [`TypeEnv::reg_lookup`] finding none means the role
    /// does not exist. The default knows no roles.
    fn knows_roles(&self) -> bool {
        false
    }
    /// The text search configuration with this OID. The default knows the builtin ones.
    fn ts_config(&self, oid: Oid) -> Option<crate::tsearch::ConfigDef> {
        crate::tsearch::config::builtin_config(oid)
    }
    /// The text search dictionary with this OID. The default knows the builtin ones.
    fn ts_dictionary(&self, oid: Oid) -> Result<Option<std::sync::Arc<crate::tslex::Dictionary>>> {
        crate::tsearch::config::builtin_dictionary(oid)
    }
}

/// Run-time services. Implementations use interior mutability (methods take `&self`).
// CONTRACT
pub trait SessionContext {
    /// `statement_timestamp()` as a TimestampTz value (µs since 2000-01-01 UTC).
    fn statement_timestamp(&self) -> i64;
    /// `transaction_timestamp()` / `now()` / `CURRENT_TIMESTAMP`.
    fn transaction_timestamp(&self) -> i64;
    /// `clock_timestamp()`: wall clock at call time.
    fn clock_timestamp(&self) -> i64;
    /// Fill `buf` with cryptographically strong random bytes (`gen_random_uuid`, `uuidv4/7`).
    fn fill_random(&self, buf: &mut [u8]);
    /// Session PRNG for `random()` & friends: uniform in [0, 1).
    fn random_f64(&self) -> f64;
    /// Uniform integer in [0, max] from the session PRNG.
    fn random_through(&self, max: u64) -> u64;
    /// `setseed(seed)`: reseed the session PRNG (`seed` already validated to [-1, 1]).
    fn set_seed(&self, seed: f64);
    /// Emit a NOTICE/WARNING (PgError with severity Notice/Warning).
    fn notice(&self, notice: PgError);
    /// Evaluate a proc whose `module` is `ImplModule::External` (catalog/session/engine functions such
    /// as `nextval`, `current_user`, `pg_get_expr`, `has_table_privilege`). Strictness is already
    /// handled by the caller (`func::FuncHandle::call`).
    fn call_external(&self, proc: &BuiltinProc, args: &[Datum]) -> Result<Datum>;
    /// Set-returning variant of `call_external` (e.g. `pg_get_keywords`, `pg_options_to_table`).
    fn call_external_set(&self, proc: &BuiltinProc, args: &[Datum]) -> Result<SetIter>;
    /// OID of the configuration named by `default_text_search_config`.
    fn default_ts_config(&self) -> Result<Oid> {
        Err(PgError::unimplemented("FTS-01", "default_text_search_config outside a session"))
    }
}

/// `DateStyle` output format component.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum DateStyle {
    #[default]
    Iso,
    Postgres,
    Sql,
    German,
}

/// `DateStyle` field-order component (input disambiguation + Postgres/SQL output).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum DateOrder {
    #[default]
    Mdy,
    Dmy,
    Ymd,
}

/// `IntervalStyle`.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum IntervalStyle {
    #[default]
    Postgres,
    PostgresVerbose,
    SqlStandard,
    Iso8601,
}

/// `bytea_output`.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum ByteaOutput {
    #[default]
    Hex,
    Escape,
}

/// Session `TimeZone` setting (parsed by `datetime::tz::parse_timezone_setting`).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq, Hash, Default)]
pub enum TimeZoneSetting {
    /// `UTC` / `GMT` / `Etc/UTC` / `Z` (the pinned oracle setting).
    #[default]
    Utc,
    /// A fixed offset, e.g. `SET TIME ZONE '+05:30'` or `INTERVAL '-08:00' HOUR TO MINUTE`.
    /// `secs_east` is ISO-sign (east of Greenwich positive: `+05:30` → 19800). `name` is what SHOW prints.
    Fixed { name: String, secs_east: i32 },
    /// An IANA zone name (`America/New_York`). Requires tz rules PGArbor does not ship yet: every
    /// conversion through it returns 0A000 (see contracts/crates/pgarbor-types.md, known gaps).
    Named(String),
}

/// Built-in PostgreSQL 18.7 `timezone_abbreviations` sets.
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TzAbbrevSet {
    #[default]
    Default,
    Australia,
    India,
}

impl TzAbbrevSet {
    /// Parse a built-in `timezone_abbreviations` setting name (ASCII case-insensitive).
    pub fn parse(s: &str) -> Option<Self> {
        if s.eq_ignore_ascii_case("default") {
            Some(Self::Default)
        } else if s.eq_ignore_ascii_case("australia") {
            Some(Self::Australia)
        } else if s.eq_ignore_ascii_case("india") {
            Some(Self::India)
        } else {
            None
        }
    }

    /// Canonical PostgreSQL display name for this set.
    pub fn canonical_name(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::Australia => "Australia",
            Self::India => "India",
        }
    }
}

/// GUC-derived I/O configuration. `Default` = pinned oracle settings:
/// `DateStyle=ISO, MDY`, `IntervalStyle=postgres`, `TimeZone=UTC`, `extra_float_digits=1`, `bytea_output=hex`.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct IoConfig {
    pub date_style: DateStyle,
    pub date_order: DateOrder,
    pub interval_style: IntervalStyle,
    /// -15..=3. Values > 0 select shortest-round-trip float output (PG12+); <= 0 select `%.{15+n}g`.
    pub extra_float_digits: i32,
    pub bytea_output: ByteaOutput,
    pub time_zone: TimeZoneSetting,
    /// `xmloption = document` (true) or `content` (false, the default).
    pub xml_option_document: bool,
    /// `xmlbinary = hex` (true) or `base64` (false, the default).
    pub xml_binary_hex: bool,
    /// `client_encoding` as `pg_enc` number.
    pub client_encoding: i32,
    /// `max_stack_depth` in kB (the limit a recursive input names in its 54001 hint).
    pub max_stack_depth_kb: u32,
    /// `composite_type_mismatch`.
    pub composite_mismatch: CompositeMismatch,
    /// `array_nulls`: when true (default), unquoted `NULL` in array input is SQL NULL.
    pub array_nulls: bool,
    /// `quote_all_identifiers`: when true, generated SQL identifiers are always double-quoted.
    pub quote_all_identifiers: bool,
    /// `timezone_abbreviations`: built-in abbreviation override set (`Default`, `Australia`, `India`).
    pub timezone_abbreviations: TzAbbrevSet,
}

/// What reading a composite value altered after its creation does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CompositeMismatch {
    #[default]
    Error,
    Warn,
    Disabled,
}

impl Default for IoConfig {
    fn default() -> IoConfig {
        IoConfig {
            date_style: DateStyle::Iso,
            date_order: DateOrder::Mdy,
            interval_style: IntervalStyle::Postgres,
            extra_float_digits: 1,
            bytea_output: ByteaOutput::Hex,
            time_zone: TimeZoneSetting::Utc,
            xml_option_document: false,
            xml_binary_hex: false,
            client_encoding: crate::text::encoding::UTF8,
            max_stack_depth_kb: 2048,
            composite_mismatch: CompositeMismatch::Error,
            array_nulls: true,
            quote_all_identifiers: false,
            timezone_abbreviations: TzAbbrevSet::Default,
        }
    }
}

/// Borrowed context for type input/output.
// CONTRACT
#[derive(Clone, Copy)]
pub struct IoCtx<'a> {
    pub env: &'a dyn TypeEnv,
    pub config: &'a IoConfig,
    /// Transaction start timestamp (TimestampTz µs) for the special inputs 'now', 'today',
    /// 'tomorrow', 'yesterday'. `None` (e.g. decoding outside a session) makes those inputs fail with
    /// 0A000 rather than guessing a clock.
    pub now: Option<i64>,
}

impl<'a> IoCtx<'a> {
    pub fn new(env: &'a dyn TypeEnv, config: &'a IoConfig) -> IoCtx<'a> {
        IoCtx { env, config, now: None }
    }
    /// How text goes between the client and the database.
    pub fn codec(&self) -> crate::text::encoding::TextCodec {
        crate::text::encoding::TextCodec { client: self.config.client_encoding, server: self.env.database_text().encoding }
    }
    /// Same context with the transaction timestamp set.
    pub fn with_now(self, now: i64) -> IoCtx<'a> {
        IoCtx { now: Some(now), ..self }
    }
}

/// Borrowed context for a function / operator / cast / aggregate invocation.
// CONTRACT
#[derive(Clone, Copy)]
pub struct FuncCtx<'a> {
    pub env: &'a dyn TypeEnv,
    pub io: &'a IoConfig,
    pub session: &'a dyn SessionContext,
    /// Actual (resolved, non-polymorphic) argument types of THIS call, parallel to `args`.
    /// Polymorphic implementations (`to_jsonb(anyelement)`, `array_append`, `pg_typeof`) read them.
    pub arg_types: &'a [TypeId],
    /// Resolved result type of this call (typmod included when known).
    pub result_type: TypeId,
    /// Input collation OID (0 = none/default).
    pub collation: Oid,
}

impl<'a> FuncCtx<'a> {
    /// The I/O context derived from this call context.
    pub fn io_ctx(&self) -> IoCtx<'a> {
        IoCtx { env: self.env, config: self.io, now: Some(self.session.transaction_timestamp()) }
    }
    /// The bytes PostgreSQL stores for `text` in the session's database.
    pub fn server_bytes<'t>(&self, text: &'t str) -> std::borrow::Cow<'t, [u8]> {
        crate::text::encoding::server_bytes(self.env.database_text().encoding, text)
    }
    /// How the input collation classifies and case-maps characters.
    pub fn ctype(&self) -> crate::text::locale::Ctype {
        use crate::text::{collate::TextOrder, locale};
        match self.collation {
            0 | crate::oids::DEFAULT_COLLATION => self.env.database_text().ctype,
            c => match self.env.text_order() {
                TextOrder::Icu(_) => locale::Ctype::UnicodeFull,
                _ if c < pgarbor_common::FIRST_NORMAL_OID => locale::builtin_ctype(c).unwrap_or_default(),
                _ => self.env.collation_ctype(c),
            },
        }
    }
    /// Same context with different argument / result types (used when one implementation calls another).
    pub fn with_types(&self, arg_types: &'a [TypeId], result_type: TypeId) -> FuncCtx<'a> {
        FuncCtx { arg_types, result_type, ..*self }
    }
    /// Actual type of argument `i`, or `unknown` if the caller did not supply it.
    pub fn arg_type(&self, i: usize) -> TypeId {
        self.arg_types.get(i).copied().unwrap_or(TypeId::UNKNOWN)
    }
}

/// A deterministic `SessionContext` for unit tests and for embedders that need no engine services:
/// fixed timestamps, xorshift PRNG, notices collected in memory, external functions unsupported.
#[derive(Debug)]
pub struct TestSession {
    pub now: i64,
    pub rng_state: Cell<u128>,
    pub notices: RefCell<Vec<PgError>>,
}

impl Default for TestSession {
    fn default() -> TestSession {
        TestSession { now: 0, rng_state: Cell::new(crate::prng::seeded(0)), notices: RefCell::new(Vec::new()) }
    }
}

impl SessionContext for TestSession {
    fn statement_timestamp(&self) -> i64 {
        self.now
    }
    fn transaction_timestamp(&self) -> i64 {
        self.now
    }
    fn clock_timestamp(&self) -> i64 {
        self.now
    }
    fn fill_random(&self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let v = crate::prng::next_u64(&self.rng_state).to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
    }
    fn random_f64(&self) -> f64 {
        crate::prng::next_f64(&self.rng_state)
    }
    fn random_through(&self, max: u64) -> u64 {
        crate::prng::next_through(&self.rng_state, max)
    }
    fn set_seed(&self, seed: f64) {
        self.rng_state.set(crate::prng::seeded_from_f64(seed));
    }
    fn notice(&self, notice: PgError) {
        self.notices.borrow_mut().push(notice);
    }
    fn call_external(&self, proc: &BuiltinProc, _args: &[Datum]) -> Result<Datum> {
        Err(PgError::new(
            pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED,
            format!("function {} requires an engine session", proc.name),
        ))
    }
    fn call_external_set(&self, proc: &BuiltinProc, _args: &[Datum]) -> Result<SetIter> {
        Err(PgError::new(
            pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED,
            format!("function {} requires an engine session", proc.name),
        ))
    }
}
