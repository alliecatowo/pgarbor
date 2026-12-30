//! CREATE SEQUENCE / ALTER SEQUENCE (definition only). Lease CAT-16. PG sources:
//! `commands/sequence.c` (`DefineSequence`, `AlterSequence`, `init_params`, `process_owned_by`,
//! `sequence_options`), `catalog/pg_sequence.c`.
//!
//! The catalog stores the DEFINITION ([`Sequence`]); the mutable state lives in space 2 and is
//! managed by `pgarbor_core::sequence::store` (non-transactional `nextval`). So:
//! - CREATE SEQUENCE queues `FollowUp::CreateSequenceState{sequence}` (the executor reads the
//!   definition and calls `store::create` with start/increment/min/max/cache/cycle);
//! - ALTER SEQUENCE RESTART queues `FollowUp::RestartSequence{sequence, value}`; changing
//!   increment/bounds/cycle/cache changes the definition (the core re-reads it per `nextval`
//!   through its params struct; the executor passes new params with the follow-up if needed);
//! - DROP is `drop.rs` (queues `DropSequenceState`).
//!
//! Renaming / SET SCHEMA / OWNER TO are `alter_column::{rename_relation, set_relation_schema,
//! alter_relation_owner}`.
//!
//! ## [`resolve_sequence_options`] (PG `init_params`), pure and unit-testable
//! Inputs: the written options, the existing sequence (ALTER) or `None` (CREATE), and the
//! `forced_type` (identity/serial columns force the column's type). Result: the full definition
//! values. Rules (oracle-verified for PG 18.6):
//! - type: `AS smallint|integer|bigint` (21/23/20) else 22023 `errors::sequence_bad_type`; default
//!   bigint (20) for CREATE, unchanged for ALTER.
//! - `increment`: default 1; 0 -> 22023 `INCREMENT must not be zero`.
//! - ascending (increment > 0) defaults: `min = 1`, `max = type max`, `start = min`.
//!   Descending: `max = -1`, `min = type min`, `start = max`. `NO MINVALUE`/`NO MAXVALUE`
//!   (`SeqBound::Default`) reset to those defaults.
//! - explicit bounds are checked against the type range: 22023 `MAXVALUE (100000) is out of range
//!   for sequence data type smallint` / `MINVALUE (...)`; `START` and `RESTART` likewise 22023
//!   `START value (x) cannot be less than MINVALUE (y)` / `... greater than MAXVALUE`;
//!   `MINVALUE (10) must be less than MAXVALUE (5)` when min >= max.
//! - ALTER changing the TYPE: if the old min/max equalled the old type's defaults they move to the
//!   new type's defaults; otherwise they are kept and range-checked (error above).
//! - `cache` default 1; < 1 -> 22023 `CACHE (0) must be greater than zero`. `cycle` default false.
//! - ALTER without START keeps start; with `restart` the value is `Some(v)` or the (new) start.
//!
//! Return type: `ResolvedSequence`.
//!
//! ## CREATE SEQUENCE checks
//! schema creatable + CREATE privilege; name free (`check_new_relation_name`, 42P07 / NOTICE
//! skipping with `if_not_exists`); `owned_by (table, attnum)`: the table must be a table, foreign
//! table, view or partitioned table (42809 `sequence cannot be owned by relation "x"`, see
//! `check_owned_by_target`), owned by the same owner
//! as the sequence (55000 `errors::sequence_owner_mismatch`), in the same schema (55000
//! `errors::sequence_schema_mismatch`); `OWNED BY NONE` = `None`. Sequence kind `Sequence::identity`
//! = false, `owned_by` set => AUTO dependency on the column (serial semantics).
use super::spec::*;
use crate::builtin::{BOOTSTRAP_SUPERUSER, SYSTEM_RELS};
use crate::errors;
use crate::model::*;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};

const INT2: Oid = 21;
const INT4: Oid = 23;
const INT8: Oid = 20;

/// `(min, max)` of an integer sequence type; 22023 for any other type OID.
fn type_range(type_oid: Oid) -> Result<(i64, i64)> {
    match type_oid {
        INT2 => Ok((i16::MIN as i64, i16::MAX as i64)),
        INT4 => Ok((i32::MIN as i64, i32::MAX as i64)),
        INT8 => Ok((i64::MIN, i64::MAX)),
        _ => Err(errors::sequence_bad_type()),
    }
}

/// `format_type` name of a sequence type.
fn type_name(type_oid: Oid) -> &'static str {
    match type_oid {
        INT2 => "smallint",
        INT4 => "integer",
        _ => "bigint",
    }
}

/// Default MAXVALUE (PG `init_params`): ascending (or a reset type-default maximum) uses the type
/// maximum, descending uses -1.
fn default_max(increment: i64, type_max: i64, reset: bool) -> i64 {
    if increment > 0 || reset {
        type_max
    } else {
        -1
    }
}

/// Default MINVALUE: descending (or a reset type-default minimum) uses the type minimum,
/// ascending uses 1.
fn default_min(increment: i64, type_min: i64, reset: bool) -> i64 {
    if increment < 0 || reset {
        type_min
    } else {
        1
    }
}

/// Plural word of PG `errdetail_relkind_not_supported`.
fn relkind_plural(kind: RelKind) -> &'static str {
    match kind {
        RelKind::Table => "tables",
        RelKind::Index => "indexes",
        RelKind::Sequence => "sequences",
        RelKind::View => "views",
        RelKind::MatView => "materialized views",
        RelKind::CompositeType => "composite types",
        RelKind::ForeignTable => "foreign tables",
        RelKind::PartitionedTable => "partitioned tables",
        RelKind::PartitionedIndex => "partitioned indexes",
        RelKind::Toast => "TOAST tables",
    }
}

/// Target metadata for [`build_sequence`].
struct SequenceTarget<'a> {
    namespace: Oid,
    name: &'a str,
    owner: Oid,
    persistence: Persistence,
    owned_by: Option<(Oid, i16)>,
    identity: bool,
}

/// Parameters for creating an implicit serial or identity column sequence.
pub(crate) struct ColumnSequenceSpec<'a> {
    pub namespace: Oid,
    pub name: &'a str,
    pub owner: Oid,
    pub persistence: Persistence,
    pub type_oid: Oid,
    pub options: &'a SequenceOptions,
    pub owned_by: (Oid, i16),
    pub identity: bool,
}

/// Assemble the stored definition from resolved values.
fn build_sequence(oid: Oid, target: &SequenceTarget<'_>, r: &ResolvedSequence) -> Sequence {
    Sequence {
        oid,
        name: target.name.to_string(),
        namespace: target.namespace,
        owner: target.owner,
        persistence: target.persistence,
        type_oid: r.type_oid,
        start: r.start,
        increment: r.increment,
        min: r.min,
        max: r.max,
        cache: r.cache,
        cycle: r.cycle,
        owned_by: target.owned_by,
        identity: target.identity,
        acl: None,
        column_acls: Default::default(),
    }
}

/// Fully resolved sequence parameters.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedSequence {
    pub type_oid: Oid,
    pub start: i64,
    pub increment: i64,
    pub min: i64,
    pub max: i64,
    pub cache: i64,
    pub cycle: bool,
    /// ALTER ... RESTART [WITH n]: the value `nextval` must return next.
    pub restart: Option<i64>,
}

/// PG `init_params` (module docs).
// CONTRACT
pub fn resolve_sequence_options(
    options: &SequenceOptions,
    existing: Option<&Sequence>,
    forced_type: Option<Oid>,
) -> Result<ResolvedSequence> {
    let for_identity = forced_type.is_some() || existing.is_some_and(|s| s.identity);

    // AS type. On ALTER ... AS, a min/max that was the default of the OLD type moves to the NEW
    // type's default (PG `reset_max_value` / `reset_min_value`); explicit bounds are kept.
    let mut reset_max = false;
    let mut reset_min = false;
    let type_oid = match options.type_oid {
        Some(t) => {
            if !matches!(t, INT2 | INT4 | INT8) {
                return Err(if for_identity { errors::identity_bad_type() } else { errors::sequence_bad_type() });
            }
            if let Some(old) = existing {
                let (old_min, old_max) = type_range(old.type_oid)?;
                reset_max = old.max == old_max;
                reset_min = old.min == old_min;
            }
            t
        }
        None => match existing {
            Some(old) => old.type_oid,
            None => forced_type.unwrap_or(INT8),
        },
    };
    let (type_min, type_max) = type_range(type_oid)?;

    // INCREMENT BY
    let increment = match options.increment {
        Some(0) => return Err(errors::sequence_increment_zero()),
        Some(i) => i,
        None => existing.map_or(1, |s| s.increment),
    };

    // MAXVALUE (NO MAXVALUE = `SeqBound::Default`)
    let max = match options.maxvalue {
        Some(SeqBound::Value(v)) => v,
        Some(SeqBound::Default) => default_max(increment, type_max, reset_max),
        None => match existing {
            Some(old) if !reset_max => old.max,
            _ => default_max(increment, type_max, reset_max),
        },
    };
    if max < type_min || max > type_max {
        return Err(errors::sequence_bound_out_of_range("MAXVALUE", max, type_name(type_oid)));
    }

    // MINVALUE
    let min = match options.minvalue {
        Some(SeqBound::Value(v)) => v,
        Some(SeqBound::Default) => default_min(increment, type_min, reset_min),
        None => match existing {
            Some(old) if !reset_min => old.min,
            _ => default_min(increment, type_min, reset_min),
        },
    };
    if min < type_min || min > type_max {
        return Err(errors::sequence_bound_out_of_range("MINVALUE", min, type_name(type_oid)));
    }
    if min >= max {
        return Err(errors::sequence_min_not_less_than_max(min, max));
    }

    // START WITH (ALTER without START keeps the start value)
    let start = match options.start {
        Some(v) => v,
        None => match existing {
            Some(old) => old.start,
            None => {
                if increment > 0 {
                    min
                } else {
                    max
                }
            }
        },
    };
    if start < min {
        return Err(errors::sequence_start_below_min(start, min));
    }
    if start > max {
        return Err(errors::sequence_start_above_max(start, max));
    }

    // RESTART [WITH n]: bare RESTART means the (new) start value.
    let restart = match options.restart {
        None => None,
        Some(Some(v)) => Some(v),
        Some(None) => Some(start),
    };
    // Crosscheck of the restart value. PG also checks the CURRENT value against changed bounds on
    // ALTER; that value lives in sequence state, which this pure function does not see (see the
    // executor/core follow-up contract).
    if let Some(v) = restart {
        if v < min {
            return Err(errors::sequence_restart_below_min(v, min));
        }
        if v > max {
            return Err(errors::sequence_restart_above_max(v, max));
        }
    }

    // CACHE
    let cache = match options.cache {
        Some(c) if c <= 0 => return Err(errors::sequence_cache_not_positive(c)),
        Some(c) => c,
        None => existing.map_or(1, |s| s.cache),
    };

    // CYCLE
    let cycle = options.cycle.unwrap_or_else(|| existing.is_some_and(|s| s.cycle));

    Ok(ResolvedSequence { type_oid, start, increment, min, max, cache, cycle, restart })
}

impl<'a> CatalogTxn<'a> {
    /// CREATE SEQUENCE. `Ok(None)` for `IF NOT EXISTS` skip; otherwise the new OID. Queues
    /// `CreateSequenceState`.
    // CONTRACT
    pub fn create_sequence(&mut self, spec: &CreateSequenceSpec) -> Result<Option<Oid>> {
        let resolved = resolve_sequence_options(&spec.options, None, None)?;
        self.check_creatable_namespace(spec.namespace, &spec.name)?;
        self.require_schema_create(spec.namespace)?;
        if !self.check_new_relation_name(spec.namespace, &spec.name, spec.if_not_exists)? {
            return Ok(None);
        }
        if let Some((table, _attnum)) = spec.owned_by {
            self.check_owned_by_target(spec.owner, spec.namespace, table)?;
        }
        let oid = self.new_oid()?;
        let target = SequenceTarget {
            namespace: spec.namespace,
            name: &spec.name,
            owner: spec.owner,
            persistence: spec.persistence,
            owned_by: spec.owned_by,
            identity: false,
        };
        let seq = build_sequence(oid, &target, &resolved);
        self.put(CatalogObject::Sequence(seq))?;
        self.record_created(ObjectAddress::relation(oid));
        self.follow_up(FollowUp::CreateSequenceState { sequence: oid });
        Ok(Some(oid))
    }

    /// PG `process_owned_by` checks for `OWNED BY table.column` (no writes): the table must be a
    /// table, foreign table, view or partitioned table (oracle-verified for PG 18: other kinds ->
    /// 42809 `sequence cannot be owned by relation "x"` + DETAIL `This operation is not supported for
    /// <kinds>.`), then the same owner (55000) and the same schema (55000).
    fn check_owned_by_target(&self, seq_owner: Oid, seq_namespace: Oid, table: Oid) -> Result<()> {
        let data = self.data();
        let (name, kind_plural) = if let Some(rel) = data.relations.get(&table) {
            match rel.kind {
                RelKind::Table | RelKind::ForeignTable | RelKind::View | RelKind::PartitionedTable => {
                    if rel.owner != seq_owner {
                        return Err(errors::sequence_owner_mismatch());
                    }
                    if rel.namespace != seq_namespace {
                        return Err(errors::sequence_schema_mismatch());
                    }
                    return Ok(());
                }
                kind => (rel.name.as_str(), relkind_plural(kind)),
            }
        } else if let Some(seq) = data.sequences.get(&table) {
            (seq.name.as_str(), "sequences")
        } else if let Some(idx) = data.indexes.get(&table) {
            (idx.name.as_str(), "indexes")
        } else if let Some(rel) = SYSTEM_RELS.iter().find(|r| r.oid == table) {
            if rel.kind == b'i' {
                (rel.name, "indexes")
            } else if seq_owner != BOOTSTRAP_SUPERUSER {
                return Err(errors::sequence_owner_mismatch());
            } else {
                // A sequence is never made in pg_catalog, so the schemas differ.
                return Err(errors::sequence_schema_mismatch());
            }
        } else {
            return Err(errors::cache_lookup_failed("relation", table));
        };
        Err(errors::operation_not_supported_for(
            &format!("sequence cannot be owned by relation \"{name}\""),
            kind_plural,
        ))
    }

    /// ALTER SEQUENCE options (owner check, `resolve_sequence_options` against the existing
    /// definition). `owned_by`: `None` = unchanged, `Some(None)` = OWNED BY NONE, `Some(Some((t, a)))` =
    /// OWNED BY t.a (same checks as CREATE; on an identity sequence this is refused with 55000
    /// `errors::cannot_alter_identity_sequence("change ownership", seq, table)`). Direct ALTER
    /// SEQUENCE of option values on an identity sequence is allowed. Queues
    /// `FollowUp::RestartSequence{sequence, value}` when `options.restart` is set.
    // CONTRACT
    pub fn alter_sequence(&mut self, seq: Oid, options: &SequenceOptions, owned_by: Option<Option<(Oid, i16)>>) -> Result<()> {
        self.require_owner(&ObjectAddress::relation(seq))?;
        let existing = self
            .data()
            .sequences
            .get(&seq)
            .cloned()
            .ok_or_else(|| errors::cache_lookup_failed("sequence", seq))?;
        let resolved = resolve_sequence_options(options, Some(&existing), None)?;
        if let Some(change) = owned_by {
            if let Some((table, _attnum)) = change {
                self.check_owned_by_target(existing.owner, existing.namespace, table)?;
            }
            if existing.identity {
                return Err(match existing.owned_by {
                    Some((table, _)) => {
                        let table_name = self
                            .data()
                            .relations
                            .get(&table)
                            .map(|r| r.name.clone())
                            .ok_or_else(|| errors::cache_lookup_failed("relation", table))?;
                        errors::cannot_alter_identity_sequence("change ownership", &existing.name, &table_name)
                    }
                    None => PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        "cannot change ownership of identity sequence",
                    ),
                });
            }
        }
        let new_owned_by = match owned_by {
            None => existing.owned_by,
            Some(v) => v,
        };
        self.update_sequence(seq, move |s| {
            s.type_oid = resolved.type_oid;
            s.start = resolved.start;
            s.increment = resolved.increment;
            s.min = resolved.min;
            s.max = resolved.max;
            s.cache = resolved.cache;
            s.cycle = resolved.cycle;
            s.owned_by = new_owned_by;
            Ok(())
        })?;
        if let Some(value) = resolved.restart {
            self.follow_up(FollowUp::RestartSequence { sequence: seq, value });
        }
        Ok(())
    }

    /// Used by `table`/`alter_column`: create the implicit sequence of a serial/identity column
    /// (no privilege or IF NOT EXISTS handling; the name is already chosen). Returns the OID and
    /// queues `CreateSequenceState`.
    // CONTRACT
    pub(crate) fn create_column_sequence(&mut self, spec: &ColumnSequenceSpec<'_>) -> Result<Oid> {
        let oid = self.new_oid()?;
        self.create_column_sequence_as(oid, spec)
    }

    /// `create_column_sequence` with an OID reserved earlier: CREATE TABLE reserves the sequences' OIDs
    /// ahead of the table's, since PG creates them first (their pg_class rows come before the table's).
    pub(crate) fn create_column_sequence_as(&mut self, oid: Oid, spec: &ColumnSequenceSpec<'_>) -> Result<Oid> {
        let resolved = resolve_sequence_options(spec.options, None, Some(spec.type_oid))?;
        let persistence = match spec.options.logged {
            Some(true) if spec.persistence != Persistence::Temp => Persistence::Permanent,
            Some(false) if spec.persistence != Persistence::Temp => Persistence::Unlogged,
            _ => spec.persistence,
        };
        let target = SequenceTarget {
            namespace: spec.namespace,
            name: spec.name,
            owner: spec.owner,
            persistence,
            owned_by: Some(spec.owned_by),
            identity: spec.identity,
        };
        let seq = build_sequence(oid, &target, &resolved);
        self.put(CatalogObject::Sequence(seq))?;
        self.record_created(ObjectAddress::relation(oid));
        self.follow_up(FollowUp::CreateSequenceState { sequence: oid });
        Ok(oid)
    }
}

#[cfg(test)]
#[path = "sequence_tests.rs"]
mod tests;
