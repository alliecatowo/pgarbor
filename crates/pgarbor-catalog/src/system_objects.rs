//! The indexes and constraints of the system catalogs as catalog model values, for `pg_index`,
//! `pg_constraint` and their definition functions. They are not part of any snapshot: the planner
//! must not see them, since the catalogs they cover are computed on demand.

use std::sync::LazyLock;

use pgarbor_common::Oid;
use pgarbor_types::TypeId;

use crate::builtin::system_indexes::{SYSTEM_INDEXES, SYSTEM_NOT_NULLS};
use crate::builtin::{SystemRel, SYSTEM_RELS};
use crate::model::{Constraint, ConstraintKind, Index, IndexKey, IndexMethod, Persistence};

const PG_CATALOG: Oid = 11;

fn system_rel(oid: Oid) -> Option<&'static SystemRel> {
    SYSTEM_RELS.binary_search_by_key(&oid, |r| r.oid).ok().map(|i| &SYSTEM_RELS[i])
}

static INDEXES: LazyLock<Vec<Index>> = LazyLock::new(|| {
    SYSTEM_INDEXES
        .iter()
        .filter_map(|system| {
            let (index, table) = (system_rel(system.oid)?, system_rel(system.table)?);
            let keys = system
                .keys
                .iter()
                .enumerate()
                .filter_map(|(at, attnum)| {
                    let column = table.columns.iter().find(|c| c.attnum == *attnum)?;
                    Some(IndexKey {
                        column: Some(*attnum),
                        expr: None,
                        name: column.name.to_string(),
                        type_id: TypeId { oid: column.type_oid, typmod: column.typmod },
                        collation: system.collations.get(at).copied().unwrap_or(0),
                        opclass: system.opclasses.get(at).copied().unwrap_or(0),
                        descending: false,
                        nulls_first: false,
                        stat_target: None,
                        opclass_options: Vec::new(),
                        entry_collation: 0,
                        expr_collation: 0,
                    })
                })
                .collect::<Vec<_>>();
            Some(Index { checked_with: 0, filenode: 0,
                oid: system.oid,
                name: index.name.to_string(),
                namespace: PG_CATALOG,
                table: system.table,
                owner: 10,
                method: IndexMethod::Btree,
                user_am: 0,
                n_key_columns: keys.len() as u16,
                keys,
                unique: system.unique,
                nulls_not_distinct: false,
                primary: system.primary,
                exclusion: false,
                immediate: true,
                clustered: false,
                valid: true,
                state: Default::default(),
                replident: false,
                predicate: None,
                constraint: (system.constraint != 0).then_some(system.constraint),
                options: Vec::new(),
                persistence: Persistence::default(),
                parent: 0,
                tablespace: if crate::builtin::is_shared_relation(system.table) { crate::builtin::GLOBAL_TABLESPACE } else { 0 },
                citext_by_ctype: true,
                keys_by_opclass: true,
            })
        })
        .collect()
});

fn constraint(oid: Oid, name: &str, kind: ConstraintKind, table: Oid, columns: Vec<i16>, index: Oid) -> Constraint {
    Constraint {
        oid,
        name: name.to_string(),
        namespace: PG_CATALOG,
        kind,
        table,
        domain: 0,
        columns,
        index,
        deferrable: false,
        initially_deferred: false,
        detached: false,
        referenced_side: false,
        validated: true,
        enforced: true,
        is_local: true,
        inh_count: 0,
        exclusion_ops: Vec::new(),
        no_inherit: false,
        period: false,
        fk: None,
        check: None,
        parent: 0,
        triggers: Vec::new(),
    }
}

static CONSTRAINTS: LazyLock<Vec<Constraint>> = LazyLock::new(|| {
    let keys = INDEXES.iter().filter_map(|index| {
        let kind = if index.primary { ConstraintKind::PrimaryKey } else { ConstraintKind::Unique };
        Some(constraint(index.constraint?, &index.name, kind, index.table, index.indkey(), index.oid))
    });
    let not_nulls = SYSTEM_NOT_NULLS
        .iter()
        .map(|&(oid, name, table, column)| constraint(oid, name, ConstraintKind::NotNull, table, vec![column], 0));
    let mut all: Vec<Constraint> = keys.chain(not_nulls).collect();
    all.sort_by_key(|c| c.oid);
    all
});

/// Every system index.
pub fn indexes() -> &'static [Index] {
    &INDEXES
}

/// The system index `oid`.
pub fn index(oid: Oid) -> Option<&'static Index> {
    INDEXES.iter().find(|i| i.oid == oid)
}

/// Every system constraint, ordered by OID.
pub fn constraints() -> &'static [Constraint] {
    &CONSTRAINTS
}

/// The system constraint `oid`.
pub fn system_constraint(oid: Oid) -> Option<&'static Constraint> {
    CONSTRAINTS.binary_search_by_key(&oid, |c| c.oid).ok().map(|i| &CONSTRAINTS[i])
}

/// Whether `table` is a system catalog with an index.
pub fn has_index(table: Oid) -> bool {
    INDEXES.iter().any(|i| i.table == table)
}

/// One rewrite rule that initdb creates besides the `_RETURN` rules of the system views.
#[derive(Debug)]
pub struct SystemRule {
    pub oid: Oid,
    pub name: &'static str,
    pub relation: Oid,
    pub instead: bool,
    /// The condition and actions, as the pretty and the plain definition print them.
    pretty_body: &'static str,
    plain_body: &'static str,
}

impl SystemRule {
    /// `pg_get_ruledef`.
    pub fn definition(&self, pretty: bool) -> String {
        let (target, body) =
            if pretty { ("pg_settings", self.pretty_body) } else { ("pg_catalog.pg_settings", self.plain_body) };
        format!("CREATE RULE {} AS\n    ON UPDATE TO {target}{body};", self.name)
    }
}

/// The two rules that make `UPDATE pg_settings` work (`ev_type` UPDATE).
pub static SYSTEM_RULES: &[SystemRule] = &[
    SystemRule {
        oid: 12108,
        name: "pg_settings_u",
        relation: 12104,
        instead: false,
        pretty_body: "\n   WHERE new.name = old.name DO  SELECT set_config(old.name, new.setting, false) AS set_config",
        plain_body: "\n   WHERE (new.name = old.name) DO  SELECT set_config(old.name, new.setting, false) AS set_config",
    },
    SystemRule {
        oid: 12109,
        name: "pg_settings_n",
        relation: 12104,
        instead: true,
        pretty_body: " DO INSTEAD NOTHING",
        plain_body: " DO INSTEAD NOTHING",
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pg_class_has_its_three_indexes() {
        let pg_class: Vec<_> = indexes().iter().filter(|i| i.table == 1259).collect();
        assert_eq!(pg_class.len(), 3);
        let primary = pg_class.iter().find(|i| i.primary).and_then(|i| i.constraint).and_then(system_constraint);
        assert_eq!(primary.map(|c| c.name.as_str()), Some("pg_class_oid_index"));
    }
}
