//! What publications ask of UPDATE and DELETE: PG `CheckCmdReplicaIdentity` over
//! `RelationBuildPublicationDesc`, `pub_rf_contains_invalid_column` and `pub_contains_invalid_column`.

use crate::model::ext::{Publication, PublicationRel};
use crate::model::{GeneratedKind, Index, Relation, ReplicaIdentity};
use crate::snapshot::CatalogSnapshot;
use pgarbor_common::{Oid, PgError, Result, SqlState};

/// The command a row change is part of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowChange {
    Update,
    Delete,
}

fn replica_index<'a>(snap: &'a CatalogSnapshot, rel: &Relation) -> Option<&'a Index> {
    let indexes = snap.indexes_of(rel.oid);
    match rel.replica_identity {
        ReplicaIdentity::Default => indexes.into_iter().find(|i| i.primary && i.valid && i.immediate),
        ReplicaIdentity::Index => indexes.into_iter().find(|i| i.replident),
        ReplicaIdentity::Nothing | ReplicaIdentity::Full => None,
    }
}

/// The attribute number in `to` of column `attnum` of `from`, matched by name.
fn map_attnum(from: &Relation, to: &Relation, attnum: i16) -> Option<i16> {
    let name = &from.columns.iter().find(|c| c.attnum == attnum)?.name;
    to.columns.iter().find(|c| !c.dropped && &c.name == name).map(|c| c.attnum)
}

/// Whether `publication` publishes `rel`, itself or through a partitioned table above it.
fn applies(snap: &CatalogSnapshot, publication: &Publication, members: &[&PublicationRel], chain: &[Oid]) -> bool {
    publication.all_tables
        || members.iter().any(|m| m.publication == publication.oid && chain.contains(&m.relid))
        || snap.publication_schemas().iter().any(|s| {
            s.publication == publication.oid
                && chain.iter().any(|r| snap.relation(*r).is_some_and(|r| r.namespace == s.schema))
        })
}

/// Refuse to update or delete rows of `table` when a publication could not replicate the change.
pub fn check_replica_identity(snap: &CatalogSnapshot, table: Oid, change: RowChange) -> Result<()> {
    let publications = snap.publications();
    if publications.is_empty() {
        return Ok(());
    }
    let Some(rel) = snap.relation(table) else { return Ok(()) };
    if snap.is_partitioned(table) || !crate::vrel::pg_publication::is_publishable(snap, rel) {
        return Ok(());
    }
    let mut chain = vec![table];
    chain.extend(snap.attached_ancestors(table));
    let members = snap.publication_rels();
    let identity: Vec<i16> = replica_index(snap, rel)
        .map(|index| {
            index.keys[..usize::from(index.n_key_columns).min(index.keys.len())]
                .iter()
                .filter_map(|k| k.column)
                .collect()
        })
        .unwrap_or_default();
    let full = rel.replica_identity == ReplicaIdentity::Full;

    let (mut updates, mut deletes) = (false, false);
    // Which of row filter, column list and generated columns gets in the way of this change.
    let (mut bad_filter, mut bad_list, mut bad_generated) = (false, false, false);
    for publication in publications.iter().copied() {
        if !applies(snap, publication, &members, &chain) {
            continue;
        }
        updates |= publication.update;
        deletes |= publication.delete;
        let published = match change {
            RowChange::Update => publication.update,
            RowChange::Delete => publication.delete,
        };
        if !published {
            continue;
        }
        // Through the partition root, the filter and list of the topmost published ancestor count.
        let publish_as = if publication.via_partition_root {
            chain.iter().rev().copied().find(|r| applies(snap, publication, &members, &[*r])).unwrap_or(table)
        } else {
            table
        };
        let Some(target) = snap.relation(publish_as) else { continue };
        let member = members
            .iter()
            .find(|m| m.publication == publication.oid && m.relid == publish_as)
            .filter(|_| !publication.all_tables);
        if let Some(qual) = member.and_then(|m| m.qual.as_ref()).filter(|_| !full) {
            bad_filter |= qual
                .depends_on
                .iter()
                .filter(|d| d.oid == publish_as && d.sub_id != 0)
                .filter_map(|d| i16::try_from(d.sub_id).ok())
                .any(|a| !map_attnum(target, rel, a).is_some_and(|a| identity.contains(&a)));
        }
        let list = member.and_then(|m| m.columns.as_ref());
        let unsent = |kind: Option<GeneratedKind>| match kind {
            Some(GeneratedKind::Stored) => !publication.generated_stored,
            Some(GeneratedKind::Virtual) => true,
            None => false,
        };
        if full {
            bad_list |= list.is_some();
            bad_generated |= list.is_none() && rel.columns.iter().any(|c| !c.dropped && unsent(c.generated));
            continue;
        }
        for &attnum in &identity {
            match list {
                None => {
                    bad_generated |= unsent(rel.columns.iter().find(|c| c.attnum == attnum).and_then(|c| c.generated));
                }
                Some(list) => bad_list |= !map_attnum(rel, target, attnum).is_some_and(|a| list.contains(&a)),
            }
        }
    }

    let verb = match change {
        RowChange::Update => format!("cannot update table \"{}\"", rel.name),
        RowChange::Delete => format!("cannot delete from table \"{}\"", rel.name),
    };
    let detail = if bad_filter {
        Some("Column used in the publication WHERE expression is not part of the replica identity.")
    } else if bad_list {
        Some("Column list used by the publication does not cover the replica identity.")
    } else if bad_generated {
        Some("Replica identity must not contain unpublished generated columns.")
    } else {
        None
    };
    if let Some(detail) = detail {
        return Err(PgError::new(SqlState::INVALID_COLUMN_REFERENCE, verb).with_detail(detail));
    }
    if replica_index(snap, rel).is_some() || full {
        return Ok(());
    }
    let (publishes, what, hint) = match change {
        RowChange::Update => (updates, "updates", "updating the table"),
        RowChange::Delete => (deletes, "deletes", "deleting from the table"),
    };
    if !publishes {
        return Ok(());
    }
    Err(PgError::new(
        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        format!("{verb} because it does not have a replica identity and publishes {what}"),
    )
    .with_hint(format!("To enable {hint}, set REPLICA IDENTITY using ALTER TABLE.")))
}
