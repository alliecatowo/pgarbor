//! [`CatalogObject`]: the unit of catalog persistence (one KV row in space 1).
//!
//! Fully implemented, frozen (v1).
use super::*;
use pgarbor_common::Oid;
use serde::{Deserialize, Serialize};

/// A trigger (`pg_trigger` row). Every field after `events` was added after the first on-disk version
/// and defaults to the only shape that version could store: an enabled BEFORE ROW trigger.
///
/// Invariants:
/// - `events` is in `TriggerEvent` order without duplicates and never empty.
/// - `columns` (`tgattr`) is only non-empty when `Update` is one of the events.
/// - `constraint != 0` marks a constraint trigger; it is always `After` and `row`.
/// - `when.sql` names columns as `old.x` / `new.x`; its dependencies point at `relation`'s columns.
/// - `parent != 0` marks the clone of a partitioned table's row trigger.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Trigger {
    pub oid: Oid,
    pub relation: Oid,
    pub function: Oid,
    pub name: String,
    pub events: Vec<TriggerEvent>,
    #[serde(default)]
    pub timing: TriggerTiming,
    /// FOR EACH ROW (false: FOR EACH STATEMENT).
    #[serde(default = "row_level")]
    pub row: bool,
    /// `UPDATE OF` columns in the order they were written.
    #[serde(default)]
    pub columns: Vec<i16>,
    /// `TG_ARGV`.
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub when: Option<StoredExpr>,
    /// `REFERENCING OLD TABLE AS`.
    #[serde(default)]
    pub old_table: Option<String>,
    /// `REFERENCING NEW TABLE AS`.
    #[serde(default)]
    pub new_table: Option<String>,
    /// `tgconstraint`: the pg_constraint row of a constraint trigger.
    #[serde(default)]
    pub constraint: Oid,
    /// `tgconstrrelid`: the table named by `FROM`.
    #[serde(default)]
    pub constraint_relation: Oid,
    #[serde(default)]
    pub deferrable: bool,
    #[serde(default)]
    pub initially_deferred: bool,
    #[serde(default)]
    pub enabled: TriggerEnabled,
    /// `tgparentid`.
    #[serde(default)]
    pub parent: Oid,
}

fn row_level() -> bool {
    true
}

impl Trigger {
    /// `pg_trigger.tgtype` (`pg_trigger.h` TRIGGER_TYPE_* bits).
    pub fn type_bits(&self) -> i16 {
        let mut bits = i16::from(self.row);
        bits |= match self.timing {
            TriggerTiming::Before => 2,
            TriggerTiming::After => 0,
            TriggerTiming::InsteadOf => 64,
        };
        self.events.iter().fold(bits, |b, e| b | e.type_bit())
    }

    /// Whether the trigger fires under `session_replication_role` (`replica` or not).
    pub fn fires_for_role(&self, replica: bool) -> bool {
        self.enabled.fires(replica)
    }
}

/// Events in the order `pg_get_triggerdef` prints them.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TriggerEvent {
    Insert,
    Delete,
    Update,
    Truncate,
}

impl TriggerEvent {
    pub fn type_bit(self) -> i16 {
        match self {
            TriggerEvent::Insert => 4,
            TriggerEvent::Delete => 8,
            TriggerEvent::Update => 16,
            TriggerEvent::Truncate => 32,
        }
    }
    /// `TG_OP` and the keyword of the event.
    pub fn sql(self) -> &'static str {
        match self {
            TriggerEvent::Insert => "INSERT",
            TriggerEvent::Delete => "DELETE",
            TriggerEvent::Update => "UPDATE",
            TriggerEvent::Truncate => "TRUNCATE",
        }
    }
}

// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TriggerTiming {
    #[default]
    Before,
    After,
    InsteadOf,
}

impl TriggerTiming {
    /// `TG_WHEN` and the keywords of the timing.
    pub fn sql(self) -> &'static str {
        match self {
            TriggerTiming::Before => "BEFORE",
            TriggerTiming::After => "AFTER",
            TriggerTiming::InsteadOf => "INSTEAD OF",
        }
    }
}

/// `tgenabled` / `evtenabled`.
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TriggerEnabled {
    #[default]
    Origin,
    Disabled,
    Replica,
    Always,
}

impl TriggerEnabled {
    pub fn as_char(self) -> u8 {
        match self {
            TriggerEnabled::Origin => b'O',
            TriggerEnabled::Disabled => b'D',
            TriggerEnabled::Replica => b'R',
            TriggerEnabled::Always => b'A',
        }
    }

    /// Whether it fires when `session_replication_role` is `replica` (or `origin` / `local`).
    pub fn fires(self, replica: bool) -> bool {
        match self {
            TriggerEnabled::Always => true,
            TriggerEnabled::Disabled => false,
            TriggerEnabled::Origin => !replica,
            TriggerEnabled::Replica => replica,
        }
    }
}

/// Persisted object kind = the kind byte of its key (`persist::keys`).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ObjKind {
    Namespace,
    Relation,
    Index,
    Sequence,
    Type,
    Constraint,
    Function,
    Role,
    RoleMembership,
    Database,
    /// pg_description row (key is a `DescriptionKey`, not an OID).
    Description,
    /// pg_seclabel / pg_shseclabel row (key is a `SecLabelKey`, not an OID; value is the label).
    SecLabel,
    /// Extensibility objects (`ExtObject`, amendment pgarbor-catalog-09).
    Ext,
    Trigger,
    /// Planner statistics; the key OID is the relation's (amendment pgarbor-catalog-statistics).
    Stats,
    /// pg_tablespace row (amendment pgarbor-catalog-tablespaces).
    Tablespace,
    /// pg_replication_origin row; its OID is its `roident`.
    ReplicationOrigin,
    /// pg_parameter_acl row (amendment pgarbor-catalog-parameter-acl).
    ParameterAcl,
    /// A subscription, an `ExtObject` kept with the shared rows: `pg_subscription` is one for all databases.
    Subscription,
}

impl ObjKind {
    /// Key kind byte.
    pub fn byte(self) -> u8 {
        match self {
            ObjKind::Namespace => b'n',
            ObjKind::Relation => b'r',
            ObjKind::Index => b'i',
            ObjKind::Sequence => b'S',
            ObjKind::Type => b't',
            ObjKind::Constraint => b'c',
            ObjKind::Function => b'f',
            ObjKind::Role => b'a',
            ObjKind::RoleMembership => b'm',
            ObjKind::Database => b'd',
            ObjKind::Description => b'D',
            ObjKind::SecLabel => b'L',
            ObjKind::Ext => b'x',
            ObjKind::Subscription => b'u',
            ObjKind::Trigger => b'g',
            ObjKind::Stats => b's',
            ObjKind::Tablespace => b'T',
            ObjKind::ReplicationOrigin => b'o',
            ObjKind::ParameterAcl => b'p',
        }
    }
    pub fn from_byte(b: u8) -> Option<ObjKind> {
        Some(match b {
            b'n' => ObjKind::Namespace,
            b'r' => ObjKind::Relation,
            b'i' => ObjKind::Index,
            b'S' => ObjKind::Sequence,
            b't' => ObjKind::Type,
            b'c' => ObjKind::Constraint,
            b'f' => ObjKind::Function,
            b'a' => ObjKind::Role,
            b'm' => ObjKind::RoleMembership,
            b'd' => ObjKind::Database,
            b'D' => ObjKind::Description,
            b'L' => ObjKind::SecLabel,
            b'x' => ObjKind::Ext,
            b'u' => ObjKind::Subscription,
            b'g' => ObjKind::Trigger,
            b's' => ObjKind::Stats,
            b'T' => ObjKind::Tablespace,
            b'o' => ObjKind::ReplicationOrigin,
            b'p' => ObjKind::ParameterAcl,
            _ => return None,
        })
    }
    /// All OID-keyed kinds (everything but Description and SecLabel).
    pub const OID_KINDS: [ObjKind; 17] = [
        ObjKind::Namespace,
        ObjKind::Relation,
        ObjKind::Index,
        ObjKind::Sequence,
        ObjKind::Type,
        ObjKind::Constraint,
        ObjKind::Function,
        ObjKind::Role,
        ObjKind::RoleMembership,
        ObjKind::Database,
        ObjKind::Ext,
        ObjKind::Trigger,
        ObjKind::Stats,
        ObjKind::Tablespace,
        ObjKind::ReplicationOrigin,
        ObjKind::ParameterAcl,
        ObjKind::Subscription,
    ];
}

/// The privileges on one configuration parameter that differ from the default (`pg_parameter_acl`, shared by
/// all databases). Every parameter is owned by the bootstrap superuser, and a parameter without a row has the
/// default ACL.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParameterAcl {
    pub oid: Oid,
    /// `parname`: the parameter name in lower case.
    pub name: String,
    pub acl: Acl,
}

/// A replication origin (`pg_replication_origin`, shared by all databases). `oid` is its `roident`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicationOrigin {
    pub oid: Oid,
    pub name: String,
}

/// One OID-keyed catalog object.
// CONTRACT
#[allow(clippy::large_enum_variant, reason = "Public CONTRACT enum CatalogObject matched across downstream crates; boxing requires a cross-crate change.")]
#[derive(Clone, Debug, PartialEq)]
pub enum CatalogObject {
    Namespace(Namespace),
    Relation(Relation),
    Index(Index),
    Sequence(Sequence),
    Type(TypeObj),
    Constraint(Constraint),
    Function(Function),
    Role(Role),
    RoleMembership(RoleMembership),
    Database(Database),
    Ext(ExtObject),
    Trigger(Trigger),
    /// Shared: a DDL statement copies the catalog data, and collected statistics can be large.
    Stats(std::sync::Arc<RelationStats>),
    Tablespace(Tablespace),
    ReplicationOrigin(ReplicationOrigin),
    ParameterAcl(ParameterAcl),
}

impl CatalogObject {
    /// The object that the row describes; `None` for rows about another object.
    pub fn address(&self) -> Option<ObjectAddress> {
        Some(match self {
            CatalogObject::Namespace(n) => ObjectAddress::namespace(n.oid),
            CatalogObject::Relation(r) => ObjectAddress::relation(r.oid),
            CatalogObject::Index(i) => ObjectAddress::relation(i.oid),
            CatalogObject::Sequence(s) => ObjectAddress::relation(s.oid),
            CatalogObject::Type(t) => ObjectAddress::type_(t.oid),
            CatalogObject::Constraint(c) => ObjectAddress::constraint(c.oid),
            CatalogObject::Function(f) => ObjectAddress::proc(f.oid),
            CatalogObject::Role(r) => ObjectAddress::new(ObjClass::Role, r.oid),
            CatalogObject::Database(d) => ObjectAddress::new(ObjClass::Database, d.oid),
            CatalogObject::Tablespace(t) => ObjectAddress::new(ObjClass::Tablespace, t.oid),
            CatalogObject::Ext(e) => return e.address(),
            CatalogObject::Trigger(t) => ObjectAddress::new(ObjClass::Trigger, t.oid),
            CatalogObject::RoleMembership(_) | CatalogObject::Stats(_) | CatalogObject::ParameterAcl(_) => return None,
            CatalogObject::ReplicationOrigin(_) => return None,
        })
    }
    pub fn kind(&self) -> ObjKind {
        match self {
            CatalogObject::Namespace(_) => ObjKind::Namespace,
            CatalogObject::Relation(_) => ObjKind::Relation,
            CatalogObject::Index(_) => ObjKind::Index,
            CatalogObject::Sequence(_) => ObjKind::Sequence,
            CatalogObject::Type(_) => ObjKind::Type,
            CatalogObject::Constraint(_) => ObjKind::Constraint,
            CatalogObject::Function(_) => ObjKind::Function,
            CatalogObject::Role(_) => ObjKind::Role,
            CatalogObject::RoleMembership(_) => ObjKind::RoleMembership,
            CatalogObject::Database(_) => ObjKind::Database,
            CatalogObject::Trigger(_) => ObjKind::Trigger,
            CatalogObject::Stats(_) => ObjKind::Stats,
            CatalogObject::Ext(ExtObject::Subscription(_)) => ObjKind::Subscription,
            CatalogObject::Ext(_) => ObjKind::Ext,
            CatalogObject::Tablespace(_) => ObjKind::Tablespace,
            CatalogObject::ReplicationOrigin(_) => ObjKind::ReplicationOrigin,
            CatalogObject::ParameterAcl(_) => ObjKind::ParameterAcl,
        }
    }
    pub fn oid(&self) -> Oid {
        match self {
            CatalogObject::Namespace(o) => o.oid,
            CatalogObject::Relation(o) => o.oid,
            CatalogObject::Index(o) => o.oid,
            CatalogObject::Sequence(o) => o.oid,
            CatalogObject::Type(o) => o.oid,
            CatalogObject::Constraint(o) => o.oid,
            CatalogObject::Function(o) => o.oid,
            CatalogObject::Role(o) => o.oid,
            CatalogObject::RoleMembership(o) => o.oid,
            CatalogObject::Database(o) => o.oid,
            CatalogObject::Trigger(o) => o.oid,
            CatalogObject::Stats(o) => o.relation,
            CatalogObject::Ext(o) => o.oid(),
            CatalogObject::Tablespace(o) => o.oid,
            CatalogObject::ReplicationOrigin(o) => o.oid,
            CatalogObject::ParameterAcl(o) => o.oid,
        }
    }
}
