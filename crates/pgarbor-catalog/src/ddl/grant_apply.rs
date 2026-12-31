use super::*;

impl<'a> CatalogTxn<'a> {
    /// Store the changed `nspacl` (None = the default) of a built-in schema.
    pub(crate) fn store_builtin_schema_acl(&mut self, oid: Oid, owner: Oid, acl: Option<Acl>) -> Result<()> {
        let acl = match acl {
            Some(acl) => acl,
            None => acl::acldefault(AclObject::Schema, owner)?,
        };
        self.put_ext(ExtObject::BuiltinSchemaAcl(BuiltinSchemaAcl { oid, acl }))
    }

    /// Store the ACL (None = the default) of a built-in language or tablespace.
    pub(crate) fn store_builtin_object_acl(&mut self, class: ObjClass, oid: Oid, acl: Option<Acl>) -> Result<()> {
        match acl {
            Some(acl) => self.put_ext(ExtObject::BuiltinObjectAcl(BuiltinObjectAcl { class, oid, acl })),
            None if self.data().ext.contains_key(&oid) => self.remove(ObjKind::Ext, oid),
            None => Ok(()),
        }
    }

    /// Store `typacl` (None = the default) with the type, or apart for a type that has no stored row.
    pub(crate) fn store_type_acl(&mut self, oid: Oid, acl: Option<Acl>) -> Result<()> {
        if self.data().types.contains_key(&oid) {
            return self.update_type(oid, |t| {
                t.acl = acl;
                Ok(())
            });
        }
        match acl {
            Some(acl) => self.put_ext(ExtObject::TypeAcl(TypeAcl { oid, acl })),
            None if self.data().ext.contains_key(&oid) => self.remove(ObjKind::Ext, oid),
            None => Ok(()),
        }
    }

    /// Store the ACL of a configuration parameter: the row at `oid` or a new one. A default ACL has no row.
    pub(crate) fn store_parameter_acl(&mut self, oid: Option<Oid>, name: String, acl: Option<Acl>) -> Result<()> {
        match (oid, acl) {
            (Some(oid), None) => self.remove(ObjKind::ParameterAcl, oid),
            (None, None) => Ok(()),
            (oid, Some(acl)) => {
                let oid = match oid {
                    Some(oid) => oid,
                    None => self.new_oid()?,
                };
                self.put(CatalogObject::ParameterAcl(ParameterAcl { oid, name, acl }))
            }
        }
    }

    /// Relation (table, view, matview, ...): table-level privileges or column privileges.
    pub(super) fn grant_relation(&mut self, snap: &CatalogSnapshot, rel: Relation, spec: &GrantSpec, revoke: bool) -> Result<()> {
        if !spec.columns.is_empty() {
            return self.grant_relation_columns(snap, rel, spec, revoke);
        }
        let bits = relation_bits(spec.privileges)?;
        let target = AclTarget { kind: AclObject::Table, name: &rel.name, owner: rel.owner, current: rel.acl.as_ref(), privileges: bits };
        let change = self.acl_change(snap, target, spec, revoke)?;
        let table_acl = self.take_change(change);
        let mut col_acls: Vec<(i16, Option<Acl>)> = Vec::new();
        // A table-level REVOKE also revokes from every column, system columns included, and warns
        // about each one the grantor cannot revoke on (PG `expand_all_col_privileges`).
        if revoke && (bits & acl_mode::ALL_COLUMN) != 0 {
            let system = crate::model::SYSTEM_COLUMNS.iter().map(|(attnum, _)| *attnum);
            for attnum in system.chain(rel.columns.iter().map(|c| c.attnum)) {
                let Some((name, current)) = rel.column_acl(attnum) else { continue };
                let ch = self.column_acl_change(snap, &rel, ColumnAclTarget { name, current, privileges: bits & acl_mode::ALL_COLUMN }, spec, true)?;
                let acl = self.take_change(ch);
                if current.is_some() {
                    col_acls.push((attnum, acl));
                }
            }
        }
        self.update_relation_acl(rel.oid, |r| {
            r.acl = table_acl;
            for (attnum, acl) in col_acls {
                r.set_column_acl(attnum, acl);
            }
            Ok(())
        })
    }

    /// `GRANT priv (cols) ON t` / `REVOKE priv (cols) ON t`: column ACLs only; the table ACL is
    /// untouched.
    fn grant_relation_columns(
        &mut self,
        snap: &CatalogSnapshot,
        rel: Relation,
        spec: &GrantSpec,
        revoke: bool,
    ) -> Result<()> {
        let bits = requested_bits(spec.privileges, acl_mode::ALL_COLUMN, acl_mode::ALL_COLUMN, "column")?;
        let mut attnums = spec.columns.clone();
        attnums.sort_unstable();
        attnums.dedup();
        let mut col_acls: Vec<(i16, Option<Acl>)> = Vec::with_capacity(attnums.len());
        for attnum in attnums {
            // Dropped columns are invisible to name lookup, so an attnum naming one is unknown here.
            let Some((name, current)) = rel.column_acl(attnum) else { return Err(missing_column(attnum, &rel.name)) };
            let change = self.column_acl_change(snap, &rel, ColumnAclTarget { name, current, privileges: bits }, spec, revoke)?;
            let acl = self.take_change(change);
            col_acls.push((attnum, acl));
        }
        self.update_relation_acl(rel.oid, |r| {
            for (attnum, acl) in col_acls {
                r.set_column_acl(attnum, acl);
            }
            Ok(())
        })
    }

    /// `GRANT priv (cols) ON seq` / `REVOKE priv (cols) ON seq` (PG 18.7 `aclchk.c:2059-2074`):
    /// warns on non-SELECT privileges, masks to `ACL_SELECT`, and stores per-column ACLs.
    pub(super) fn grant_sequence_columns(
        &mut self,
        snap: &CatalogSnapshot,
        seq: Sequence,
        spec: &GrantSpec,
        revoke: bool,
    ) -> Result<()> {
        let mut bits = requested_bits(spec.privileges, acl_mode::ALL_COLUMN, acl_mode::ALL_COLUMN, "column")?;
        if bits & !acl_mode::SELECT != 0 {
            self.notice(
                PgError::new(
                    SqlState(*b"0LP01"),
                    format!("sequence \"{}\" only supports SELECT column privileges", seq.name),
                )
                .with_severity(Severity::Warning),
            );
            bits &= acl_mode::SELECT;
        }
        let mut attnums = spec.columns.clone();
        attnums.sort_unstable();
        attnums.dedup();
        if bits == 0 {
            for attnum in attnums {
                if sequence_column_name(attnum).is_none() {
                    return Err(missing_column(attnum, &seq.name));
                }
            }
            return Ok(());
        }
        let base_acl = acl::effective_acl(AclObject::Sequence, seq.owner, seq.acl.as_ref())?;
        let mut col_acls: Vec<(i16, Option<Acl>)> = Vec::with_capacity(attnums.len());
        for attnum in attnums {
            if sequence_column_name(attnum).is_none() {
                return Err(missing_column(attnum, &seq.name));
            }
            let ch = self.seq_column_acl_change(snap, &seq, &base_acl, attnum, spec, revoke)?;
            col_acls.push((attnum, self.take_change(ch)));
        }
        self.update_sequence(seq.oid, |s| {
            for (attnum, acl) in col_acls {
                s.set_column_acl(attnum, acl);
            }
            Ok(())
        })
    }

    pub(super) fn seq_column_acl_change(
        &self,
        snap: &CatalogSnapshot,
        seq: &Sequence,
        base_acl: &Acl,
        attnum: i16,
        spec: &GrantSpec,
        revoke: bool,
    ) -> Result<AclChange> {
        let column = sequence_column_name(attnum).ok_or_else(|| missing_column(attnum, &seq.name))?;
        let req = AclRequest {
            snapshot: snap,
            kind: AclObject::Column,
            object_name: column,
            owner: seq.owner,
            current: seq.column_acl(attnum),
            caller: self.current_user(),
            grantor: spec.grantor,
            privileges: acl_mode::SELECT,
            all: spec.privileges == PrivilegeSet::All,
            grantees: &spec.grantees,
            grant_option: spec.grant_option,
            cascade: spec.cascade,
        };
        acl::column_privileges(&req, !revoke, &seq.name, base_acl)
    }

    /// Non-relation objects: one ACL change, returning the new stored ACL.
    pub(super) fn grant_plain(&mut self, snap: &CatalogSnapshot, target: AclTarget<'_>, spec: &GrantSpec, revoke: bool) -> Result<Option<Acl>> {
        let change = self.acl_change(snap, target, spec, revoke)?;
        Ok(self.take_change(change))
    }

    /// Run `acl::grant_privileges` / `acl::revoke_privileges` for one object.
    fn acl_change(&self, snap: &CatalogSnapshot, target: AclTarget<'_>, spec: &GrantSpec, revoke: bool) -> Result<AclChange> {
        let req = AclRequest {
            snapshot: snap,
            kind: target.kind,
            object_name: target.name,
            owner: target.owner,
            current: target.current,
            caller: self.current_user(),
            grantor: spec.grantor,
            privileges: target.privileges,
            all: spec.privileges == PrivilegeSet::All,
            grantees: &spec.grantees,
            grant_option: spec.grant_option,
            cascade: spec.cascade,
        };
        if revoke { acl::revoke_privileges(&req) } else { acl::grant_privileges(&req) }
    }

    /// [`Self::acl_change`] for one column of `rel`.
    fn column_acl_change(&self, snap: &CatalogSnapshot, rel: &Relation, target: ColumnAclTarget<'_>, spec: &GrantSpec, revoke: bool) -> Result<AclChange> {
        let table_acl = acl::effective_acl(AclObject::Table, rel.owner, rel.acl.as_ref())?;
        let req = AclRequest {
            snapshot: snap,
            kind: AclObject::Column,
            object_name: target.name,
            owner: rel.owner,
            current: target.current,
            caller: self.current_user(),
            grantor: spec.grantor,
            privileges: target.privileges,
            all: spec.privileges == PrivilegeSet::All,
            grantees: &spec.grantees,
            grant_option: spec.grant_option,
            cascade: spec.cascade,
        };
        acl::column_privileges(&req, !revoke, &rel.name, &table_acl)
    }

    /// Queue the WARNINGs of an ACL change as notices and return the new ACL.
    pub(super) fn take_change(&mut self, change: AclChange) -> Option<Acl> {
        let AclChange { acl, warnings } = change;
        for w in warnings {
            self.notice(w);
        }
        acl
    }
}
