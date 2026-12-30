//! Reading table shapes, rows, sequences, and catalog diffs for branch apply.
use std::collections::{BTreeMap, BTreeSet, HashMap};

use pgarbor_branches::BranchRef;
use pgarbor_catalog::builtin::BOOTSTRAP_SUPERUSER;
use pgarbor_catalog::describe::describe;
use pgarbor_catalog::diff::{ChangeKind, SchemaChange};
use pgarbor_catalog::model::{ExtObject, ObjClass, TypeDef};
use pgarbor_catalog::snapshot::UserTypeRef;
use pgarbor_catalog::{CatalogData, CatalogEnv, CatalogSnapshot, ObjectAddress, SearchPath};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::keycodec::{self, KeyColumn};
use pgarbor_types::{Datum, IoCtx, TypeId};

use crate::database::Database;
use crate::session::Session;
use crate::types::{SessionOptions, StatementResult};

use super::{Row, RowChange, RowIdentity, Rows, Shape, Table, TableChanges};

pub(super) fn open(db: &Database, branch: &BranchRef) -> Result<Session> {
    let guc = |name: &str, value: &str| (name.to_string(), value.to_string());
    let startup_gucs = vec![
        guc("search_path", ""),
        guc("datestyle", "ISO, YMD"),
        guc("intervalstyle", "postgres"),
        guc("timezone", "UTC"),
        guc("extra_float_digits", "1"),
        guc("bytea_output", "hex"),
    ];
    crate::bootstrap::connect_internal_as(
        db, branch, SessionOptions { startup_gucs, ..SessionOptions::default() },
        pgarbor_catalog::builtin::BOOTSTRAP_SUPERUSER,
    )
}

fn query(session: &mut Session, sql: &str) -> Result<Vec<Row>> {
    let Some(StatementResult::Rows { rows, .. }) = session.simple_query(sql)?.pop().map(|o| o.result) else {
        return Err(PgError::internal("query returned no rows result"));
    };
    rows.into_iter()
        .map(|row| {
            row.into_iter()
                .map(|value| match value {
                    Datum::Null => Ok(None),
                    Datum::Text(text) => Ok(Some(text)),
                    _ => Err(PgError::internal("expected a text column")),
                })
                .collect()
        })
        .collect()
}

pub(super) fn scalar(session: &mut Session, sql: &str) -> Result<String> {
    query(session, sql)?
        .pop()
        .and_then(|mut row| row.pop())
        .flatten()
        .ok_or_else(|| PgError::internal("query returned no value"))
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(super) fn literal(value: &Option<String>) -> String {
    match value {
        None => "NULL".to_string(),
        Some(v) if v.contains('\\') => format!("E'{}'", v.replace('\\', "\\\\").replace('\'', "''")),
        Some(v) => format!("'{}'", v.replace('\'', "''")),
    }
}

/// User relations of the given `relkind`s, without temporary ones.
pub(super) fn tables(session: &mut Session, kinds: &str) -> Result<Vec<Table>> {
    let rows = query(
        session,
        &format!(
            "SELECT c.oid::text, n.nspname::text, c.relname::text FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind IN ({kinds}) AND c.relpersistence <> 't' \
             AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast') ORDER BY 2, 3"
        ),
    )?;
    rows.into_iter()
        .map(|row| match <[Option<String>; 3]>::try_from(row) {
            Ok([Some(oid), Some(schema), Some(name)]) => Ok(Table {
                oid: oid.parse().map_err(|_| PgError::internal("invalid relation OID"))?,
                sql: format!("{}.{}", quote(&schema), quote(&name)),
                name: format!("{schema}.{name}"),
            }),
            _ => Err(PgError::internal("incomplete pg_class row")),
        })
        .collect()
}

/// Read columns including generated keys, and identify which can be assigned directly.
pub(super) fn shape(session: &mut Session, table: &Table) -> Result<Shape> {
    let oid = scalar(session, &format!("SELECT {}::pg_catalog.regclass::oid::text", literal(&Some(table.sql.clone()))))?;
    let attributes = query(
        session,
        &format!(
            "SELECT attname::text, attnum::text, attidentity::text, attgenerated::text FROM pg_catalog.pg_attribute \
             WHERE attrelid = {oid} AND attnum > 0 AND NOT attisdropped ORDER BY attnum"
        ),
    )?;
    let primary = query(
        session,
        &format!(
            "SELECT indnkeyatts::text, indkey::text FROM pg_catalog.pg_index WHERE indrelid = {oid} AND indisprimary"
        ),
    )?;
    let key_numbers: Vec<String> = match primary.first().map(Vec::as_slice) {
        Some([Some(count), Some(numbers)]) => {
            let count = count.parse().map_err(|_| PgError::internal("indnkeyatts is not a number"))?;
            numbers.split_whitespace().take(count).map(str::to_string).collect()
        }
        _ => Vec::new(),
    };
    let unique = query(
        session,
        &format!(
            "SELECT indnkeyatts::text, indkey::text FROM pg_catalog.pg_index WHERE indrelid = {oid} \
             AND indisunique AND NOT indisprimary AND indpred IS NULL AND indexprs IS NULL"
        ),
    )?;
    let foreign = query(
        session,
        &format!(
            "SELECT conkey::text, confkey::text FROM pg_catalog.pg_constraint \
             WHERE contype = 'f' AND conrelid = {oid} AND confrelid = {oid}"
        ),
    )?;
    let mut shape = Shape {
        columns: Vec::new(),
        writable: Vec::new(),
        key: Vec::new(),
        unique: Vec::new(),
        identity_always: Vec::new(),
        self_references: Vec::new(),
    };
    let mut numbers = Vec::new();
    for row in attributes {
        let [Some(name), Some(number), identity, generated] = row.as_slice() else {
            return Err(PgError::internal("incomplete pg_attribute row"));
        };
        if key_numbers.contains(number) {
            shape.key.push(shape.columns.len());
        }
        numbers.push(number.clone());
        shape.identity_always.push(identity.as_deref() == Some("a"));
        shape.columns.push(quote(name));
        shape.writable.push(generated.as_deref() == Some(""));
    }
    let positions = |array: &str| -> Result<Vec<usize>> {
        array.trim_matches(['{', '}']).split(',')
            .map(|number| numbers.iter().position(|n| n == number))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| PgError::internal("foreign key names an unknown column"))
    };
    for row in unique {
        let [Some(count), Some(columns)] = row.as_slice() else {
            return Err(PgError::internal("incomplete pg_index row"));
        };
        let count = count.parse().map_err(|_| PgError::internal("indnkeyatts is not a number"))?;
        let columns: Vec<&str> = columns.split_whitespace().take(count).collect();
        shape.unique.push(positions(&columns.join(","))?);
    }
    for row in foreign {
        let [Some(from), Some(to)] = row.as_slice() else {
            return Err(PgError::internal("incomplete pg_constraint row"));
        };
        shape.self_references.push((positions(from)?, positions(to)?));
    }
    Ok(shape)
}

pub(super) fn read(session: &mut Session, table: &Table, shape: &Shape) -> Result<Rows> {
    // The typed values are written as text here, for faithfully replaying them, alongside the
    // original PK datums for identity.
    let mut columns = shape.columns.clone();
    columns.extend(shape.key.iter().map(|i| shape.columns[*i].clone()));
    let sql = format!("SELECT {} FROM ONLY {}", columns.join(", "), table.sql);
    let Some(StatementResult::Rows { rows: result, columns: desc, .. }) = session.simple_query(&sql)?.pop().map(|o| o.result) else {
        return Err(PgError::internal("query returned no rows result"));
    };
    let key_cols: Vec<KeyColumn> = desc.iter().skip(shape.columns.len())
        .map(|c| KeyColumn::asc(TypeId::new(c.type_oid, c.type_mod))).collect();
    let env = session.env.as_ref().ok_or_else(|| PgError::internal("branch apply query has no catalog environment"))?;
    // A name would be looked up again on the parent, where it can mean another object.
    let values_env = env.clone().with_reg_as_oid();
    let config = crate::guc_derive::io_config(&session.guc)?;
    let io = IoCtx { env: &values_env, config: &config, now: None };
    let types: Vec<TypeId> = desc.iter().map(|c| TypeId::new(c.type_oid, c.type_mod)).collect();
    let mut rows = Rows::new();
    for mut data in result {
        if data.len() != shape.columns.len() + shape.key.len() {
            return Err(PgError::internal("branch apply query has unexpected row width"));
        }
        let keys = data.split_off(shape.columns.len());
        let row: Row = data.iter().zip(&types).map(|(value, &ty)| match value {
            Datum::Null => Ok(None),
            value => pgarbor_types::io::output(&io, ty, value).map(Some),
        }).collect::<Result<_>>()?;
        let key = if shape.key.is_empty() {
            RowIdentity::WholeRow(row.clone())
        } else {
            RowIdentity::Primary(keycodec::encode_key_vec(env, &key_cols, &keys)?)
        };
        rows.entry(key).or_default().push(row);
    }
    rows.values_mut().for_each(|same| same.sort());
    Ok(rows)
}

pub(super) fn changes(before: &Rows, after: &Rows, shape: &Shape) -> Vec<RowChange> {
    let keys: BTreeSet<&RowIdentity> = before.keys().chain(after.keys()).collect();
    keys.into_iter().filter(|key| before.get(*key) != after.get(*key)).map(|key| {
        let before = before.get(key).and_then(|rows| rows.first().cloned());
        let after = after.get(key).and_then(|rows| rows.first().cloned());
        let key_values = before.as_ref().or(after.as_ref()).map_or_else(Vec::new, |row| {
            shape.key.iter().filter_map(|i| row.get(*i).cloned()).collect()
        });
        RowChange { key: key.clone(), key_values, before, after }
    }).collect()
}

/// `changes` with rows paired by an unchanged, non-null unique key instead of the primary key, so
/// that a changed primary key is replayed as an UPDATE and not as a delete, with its referential
/// actions, and an insert. A row is only paired if every such key pairs it with the same one row.
/// `None` if that pairs the rows as the primary key does.
pub(super) fn paired_by_unique(shape: &Shape, changes: &[RowChange]) -> Option<Vec<RowChange>> {
    fn values<'a>(row: &'a Row, columns: &[usize]) -> Option<Vec<&'a str>> {
        columns.iter().map(|&i| row.get(i)?.as_deref()).collect()
    }
    // For the old row of each change, the new rows matching it, and the reverse.
    let mut new_rows = vec![BTreeSet::new(); changes.len()];
    let mut old_rows = vec![BTreeSet::new(); changes.len()];
    for columns in &shape.unique {
        let new: HashMap<_, _> = changes.iter().enumerate()
            .filter_map(|(j, c)| Some((values(c.after.as_ref()?, columns)?, j)))
            .collect();
        for (i, change) in changes.iter().enumerate() {
            let found = change.before.as_ref().and_then(|row| values(row, columns));
            if let Some(&j) = found.and_then(|v| new.get(&v)) {
                new_rows[i].insert(j);
                old_rows[j].insert(i);
            }
        }
    }
    let mut to: Vec<Option<usize>> = new_rows.iter()
        .map(|found| found.first().copied().filter(|&j| found.len() == 1 && old_rows[j].len() == 1))
        .collect();
    if to.iter().enumerate().all(|(i, j)| j.is_none_or(|j| i == j)) {
        return None;
    }
    let mut taken: BTreeSet<usize> = to.iter().flatten().copied().collect();
    // The other rows keep the pairs of their primary keys, where both are still free.
    for (i, change) in changes.iter().enumerate() {
        if to[i].is_none() && change.before.is_some() && change.after.is_some() && taken.insert(i) {
            to[i] = Some(i);
        }
    }
    let mut paired = Vec::new();
    for (i, change) in changes.iter().enumerate() {
        if change.before.is_some() {
            let after = to[i].and_then(|j| changes[j].after.clone());
            paired.push(RowChange { after, ..change.clone() });
        }
        if change.after.is_some() && !taken.contains(&i) {
            paired.push(RowChange { before: None, ..change.clone() });
        }
    }
    Some(paired)
}

pub(super) fn describe_key(shape: &Shape, key: &Row) -> String {
    let names: Vec<&str> = shape.key.iter().filter_map(|&i| shape.columns.get(i).map(String::as_str)).collect();
    let values: Vec<String> = key.iter().map(literal).collect();
    format!("{}) = ({}", names.join(", "), values.join(", "))
}

/// Whether a schema change concerns the table `oid`, one of its columns or one of its constraints.
pub(super) fn on_table(change: &SchemaChange, oid: u32, base: &CatalogSnapshot, parent: &CatalogSnapshot) -> bool {
    let snap = if change.kind == ChangeKind::Removed { base } else { parent };
    let addr = change.address;
    match addr.class {
        ObjClass::Relation => addr.oid == oid,
        ObjClass::Constraint => snap.constraint(addr.oid).is_some_and(|c| c.table == oid),
        _ => false,
    }
}

/// Whether the text of a value of the type, as written at the fork, still denotes the same value on
/// the parent. Replay goes through text, so a renamed enum label could otherwise name another value,
/// and changed attributes of a composite type would shift its fields. A column keeps its type OID
/// when only the type itself changes, so the table's own definition does not show this.
fn keeps_meaning(base: &CatalogSnapshot, parent: &CatalogSnapshot, type_oid: Oid) -> bool {
    match base.user_type(type_oid) {
        // Built-in types cannot be altered.
        None => true,
        Some(UserTypeRef::TypeArray(element)) => keeps_meaning(base, parent, element),
        Some(UserTypeRef::Type(oid)) => match (base.type_obj(oid), parent.type_obj(oid)) {
            (Some(before), Some(after)) => match (&before.def, &after.def) {
                // Values added on the parent leave the existing ones as they were.
                (TypeDef::Enum { labels: before }, TypeDef::Enum { labels: after }) => {
                    before.iter().all(|b| after.iter().any(|a| a.oid == b.oid && a.label == b.label))
                }
                (TypeDef::Domain { base: before, .. }, TypeDef::Domain { base: after, .. }) => {
                    before == after && keeps_meaning(base, parent, before.oid)
                }
                (TypeDef::Range(before), TypeDef::Range(after)) => {
                    before.subtype == after.subtype && keeps_meaning(base, parent, before.subtype)
                }
                (TypeDef::Multirange { range: before, .. }, TypeDef::Multirange { range: after, .. }) => {
                    before == after && keeps_meaning(base, parent, *before)
                }
                (before, after) => before == after,
            },
            _ => false,
        },
        Some(UserTypeRef::RowType(relation) | UserTypeRef::RowTypeArray(relation)) => {
            let attributes = |snapshot: &CatalogSnapshot| {
                snapshot.relation(relation).map(|r| {
                    r.columns.iter().filter(|c| !c.dropped).map(|c| (c.attnum, c.type_id)).collect::<Vec<_>>()
                })
            };
            let before = attributes(base);
            before.is_some()
                && before == attributes(parent)
                && before.into_iter().flatten().all(|(_, t)| keeps_meaning(base, parent, t.oid))
        }
    }
}

/// The parent's catalog with each role that was renamed since the fork under its old name. An owner
/// or grantee is the same role whatever it is called, so the objects naming it did not change. A role
/// whose old name another role has taken keeps its new one.
pub(super) fn with_fork_role_names(base: &CatalogSnapshot, parent: &CatalogSnapshot) -> Result<CatalogSnapshot> {
    let mut data = parent.data().clone();
    let mut taken: BTreeSet<String> = data.roles.values().map(|r| r.name.clone()).collect();
    for (oid, role) in data.roles.iter_mut() {
        if let Some(old) = base.role(*oid)
            && old.name != role.name && taken.insert(old.name.clone()) {
                role.name = old.name.clone();
            }
    }
    CatalogSnapshot::build(parent.version(), data)
}

pub(super) fn branch_change(both_sides: bool) -> &'static str {
    match both_sides {
        true => "changed on both sides",
        false => "changed on the branch (schema changes are not applied)",
    }
}

/// Keys whose values differ, or that only one of the maps has.
fn differing<V: PartialEq>(a: &BTreeMap<Oid, V>, b: &BTreeMap<Oid, V>) -> BTreeSet<Oid> {
    a.keys().chain(b.keys()).copied().filter(|oid| a.get(oid) != b.get(oid)).collect()
}

/// Names of the objects that differ between `base` and `side` and that the schema diff does not
/// describe: triggers, policies, rules, tablespaces, databases, role memberships, and operators, extensions and the like.
pub(super) fn other_changes(base: &CatalogSnapshot, side: &CatalogSnapshot) -> Result<BTreeSet<String>> {
    let (a, b) = (base.data(), side.data());
    let mut changed: Vec<ObjectAddress> =
        differing(&a.triggers, &b.triggers).into_iter().map(|oid| ObjectAddress::new(ObjClass::Trigger, oid)).collect();
    let shared = [
        (ObjClass::Tablespace, differing(&a.tablespaces, &b.tablespaces)),
        (ObjClass::Database, differing(&a.databases, &b.databases)),
    ];
    changed.extend(shared.into_iter().flat_map(|(class, oids)| oids.into_iter().map(move |oid| ObjectAddress::new(class, oid))));
    let mut unaddressed = BTreeSet::new();
    for oid in differing(&a.ext, &b.ext) {
        let Some(object) = b.ext.get(&oid).or_else(|| a.ext.get(&oid)) else { continue };
        // These have no object address of their own, so they are named here.
        match object {
            ExtObject::DefaultAcl(_) => unaddressed.insert(format!("default privileges with OID {oid}")),
            ExtObject::RoleSetting(_) => unaddressed.insert(format!("role setting with OID {oid}")),
            ExtObject::DroppedBuiltin(_) => unaddressed.insert(format!("dropped built-in object with OID {oid}")),
            _ => {
                changed.extend(object.address());
                false
            }
        };
    }
    for (oid, old) in &a.relations {
        let Some(new) = b.relations.get(oid).filter(|new| *new != old) else { continue };
        let policies = |list: &[pgarbor_catalog::model::Policy]| list.iter().map(|p| (p.oid, p.clone())).collect();
        let rules = |list: &[pgarbor_catalog::model::Rule]| list.iter().map(|r| (r.oid, r.clone())).collect();
        let policies = differing(&policies(&old.policies), &policies(&new.policies));
        let rules = differing(&rules(&old.rules), &rules(&new.rules));
        changed.extend(policies.into_iter().map(|oid| ObjectAddress::new(ObjClass::Policy, oid)));
        changed.extend(rules.into_iter().map(|oid| ObjectAddress::new(ObjClass::Rewrite, oid)));
    }

    let path = SearchPath::parse("\"\"")?;
    let old_env = CatalogEnv::new(base.clone(), &path, BOOTSTRAP_SUPERUSER)?;
    let new_env = CatalogEnv::new(side.clone(), &path, BOOTSTRAP_SUPERUSER)?;
    let mut names = unaddressed;
    for address in changed {
        let name = match describe(&new_env, &address)? {
            Some(name) => Some(name),
            None => describe(&old_env, &address)?,
        };
        names.insert(name.unwrap_or_else(|| format!("{:?} with OID {}", address.class, address.oid)));
    }
    let role = |oid: Oid| side.role(oid).or_else(|| base.role(oid)).map_or_else(|| oid.to_string(), |r| r.name.clone());
    for oid in differing(&a.memberships, &b.memberships) {
        if let Some(m) = b.memberships.get(&oid).or_else(|| a.memberships.get(&oid)) {
            names.insert(format!("membership of role {} in role {}", role(m.member), role(m.role)));
        }
    }
    for oid in differing(&a.parameter_acls, &b.parameter_acls) {
        if let Some(p) = b.parameter_acls.get(&oid).or_else(|| a.parameter_acls.get(&oid)) {
            names.insert(format!("privileges for parameter {}", p.name));
        }
    }
    Ok(names)
}

/// Whether two catalogs define the same objects. What ANALYZE collected and who wrote the rows is not part
/// of a definition, and neither are the versions of attributes that no stored value names: those of a row
/// type that no column or type is made of.
pub(super) fn same_schema(a: &CatalogData, b: &CatalogData) -> bool {
    let used: BTreeSet<Oid> = [a, b]
        .into_iter()
        .flat_map(|data| {
            let columns = data.relations.values().flat_map(|r| r.columns.iter().map(|c| c.type_id.oid));
            let types = data.types.values().filter_map(|t| match &t.def {
                TypeDef::Domain { base, .. } => Some(base.oid),
                TypeDef::Range(range) => Some(range.subtype),
                _ => None,
            });
            columns.chain(types)
        })
        .collect();
    let definitions = |data: &CatalogData| {
        let mut definitions = CatalogData {
            stats: BTreeMap::new(),
            stats_stamp: (0, 0),
            versions: Default::default(),
            ..data.clone()
        };
        for relation in definitions.relations.values_mut() {
            if !used.contains(&relation.rowtype) && !used.contains(&relation.array_type) {
                relation.columns.iter_mut().for_each(|c| c.version = 0);
            }
        }
        definitions
    };
    definitions(a) == definitions(b)
}

pub(super) fn schema_conflicts(
    ours: &[SchemaChange],
    theirs: &[SchemaChange],
    changed: &[TableChanges],
    base: &CatalogSnapshot,
    parent: &CatalogSnapshot,
    conflicts: &mut Vec<String>,
) {
    for change in ours {
        let both = theirs.iter().any(|c| c.object_type == change.object_type && c.name == change.name);
        conflicts.push(format!("{} {} {}", change.object_type, change.name, branch_change(both)));
    }
    for t in changed {
        for column in base.relation(t.table.oid).into_iter().flat_map(|r| &r.columns).filter(|c| !c.dropped) {
            if !keeps_meaning(base, parent, column.type_id.oid) {
                conflicts.push(format!(
                    "type of column {} of table {} changed on the parent while the branch changed its rows",
                    column.name, t.table.name
                ));
            }
        }
        for change in theirs.iter().filter(|c| on_table(c, t.table.oid, base, parent)) {
            conflicts.push(format!(
                "{} {} changed on the parent while the branch changed rows of table {}",
                change.object_type, change.name, t.table.name
            ));
        }
    }
}

pub(super) fn sequence(session: &mut Session, seq: &Table) -> Result<(i64, bool)> {
    let row = query(session, &format!("SELECT last_value::text, is_called::text FROM {}", seq.sql))?;
    match row.first().map(Vec::as_slice) {
        Some([Some(value), Some(called)]) => Ok((
            value.parse().map_err(|_| PgError::internal("last_value is not a number"))?,
            called.starts_with('t'),
        )),
        _ => Err(PgError::internal("sequence returned no state")),
    }
}
