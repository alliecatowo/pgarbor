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
                        entry_collation: 0,
                    })
                })
                .collect::<Vec<_>>();
            Some(Index {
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
                replident: false,
                predicate: None,
                constraint: (system.constraint != 0).then_some(system.constraint),
                options: Vec::new(),
                persistence: Persistence::default(),
                parent: 0,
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
