//! The TOAST tables of the system catalogs and of the `information_schema` tables (PG `DECLARE_TOAST` and
//! what initdb creates), as PostgreSQL 18.6 numbers them. They hold no rows here: the values of a catalog are
//! computed, and long ones are not stored out of line.
use crate::model::relation::ToastTable;
use crate::model::{Index, Relation};
use pgarbor_common::Oid;
use std::sync::OnceLock;

/// `(catalog, its TOAST table)`, sorted by catalog.
static TOASTS: &[(Oid, ToastTable)] = &[
    toast(826, 4143, 4144),
    toast(1213, 4185, 4186),
    toast(1247, 4171, 4172),
    toast(1255, 2836, 2837),
    toast(1262, 4177, 4178),
    toast(1417, 4151, 4152),
    toast(1418, 4173, 4174),
    toast(2328, 4149, 4150),
    toast(2396, 2846, 2847),
    toast(2600, 4159, 4160),
    toast(2604, 2830, 2831),
    toast(2606, 2832, 2833),
    toast(2609, 2834, 2835),
    toast(2610, 6351, 6352),
    toast(2612, 4157, 4158),
    toast(2615, 4163, 4164),
    toast(2618, 2838, 2839),
    toast(2619, 2840, 2841),
    toast(2620, 2336, 2337),
    toast(2964, 2966, 2967),
    toast(3079, 4147, 4148),
    toast(3118, 4153, 4154),
    toast(3256, 4167, 4168),
    toast(3350, 4165, 4166),
    toast(3381, 3439, 3440),
    toast(3394, 4155, 4156),
    toast(3429, 3430, 3431),
    toast(3456, 6175, 6176),
    toast(3466, 4145, 4146),
    toast(3592, 4060, 4061),
    toast(3596, 3598, 3599),
    toast(3600, 4169, 4170),
    toast(6100, 4183, 4184),
    toast(6106, 6228, 6229),
    toast(6243, 6244, 6245),
    toast(13476, 13479, 13480),
    toast(13481, 13484, 13485),
    toast(13486, 13489, 13490),
    toast(13491, 13494, 13495),
];

const fn toast(catalog: Oid, table: Oid, index: Oid) -> (Oid, ToastTable) {
    (
        catalog,
        ToastTable {
            table,
            index,
            table_filenode: 0,
            index_filenode: 0,
            name: None,
            index_name: None,
            acl: None,
            column_acls: Vec::new(),
        },
    )
}

/// The TOAST table of a system relation.
pub fn toast_of(catalog: Oid) -> Option<ToastTable> {
    TOASTS.binary_search_by_key(&catalog, |t| t.0).ok().map(|i| TOASTS[i].1.clone())
}

/// The system relation whose TOAST table, or the index of it, is `oid`.
pub fn toasted_catalog(oid: Oid) -> Option<Oid> {
    TOASTS.iter().find(|(_, t)| t.table == oid || t.index == oid).map(|t| t.0)
}

/// Each TOAST table with its index.
pub fn system_toasts() -> &'static [(Relation, Index)] {
    static OBJECTS: OnceLock<Vec<(Relation, Index)>> = OnceLock::new();
    OBJECTS.get_or_init(|| super::builtin_relations().iter().filter_map(Relation::toast_objects).collect())
}

/// The TOAST table with the OID `oid`.
pub fn system_toast_table(oid: Oid) -> Option<&'static Relation> {
    toasted_catalog(oid)?;
    system_toasts().iter().map(|t| &t.0).find(|t| t.oid == oid)
}

/// The index of a TOAST table with the OID `oid`.
pub fn system_toast_index(oid: Oid) -> Option<&'static Index> {
    toasted_catalog(oid)?;
    system_toasts().iter().map(|t| &t.1).find(|i| i.oid == oid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toast_tables_are_found_by_catalog_and_oid() {
        assert!(TOASTS.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(system_toasts().len(), TOASTS.len());
        assert_eq!(toast_of(1262).map(|t| (t.table, t.index)), Some((4177, 4178)));
        assert_eq!(system_toast_table(4177).map(|t| t.name.as_str()), Some("pg_toast_1262"));
        assert_eq!(system_toast_index(4178).map(|i| (i.name.as_str(), i.table)), Some(("pg_toast_1262_index", 4177)));
        assert!(system_toast_table(4178).is_none() && toast_of(1259).is_none());
        assert!(crate::builtin::is_shared_relation(4177) && !crate::builtin::is_shared_relation(2836));
    }
}
