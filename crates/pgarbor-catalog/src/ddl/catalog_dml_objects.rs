//! Per-catalog column update handlers and dependency-edit persistence (split from `catalog_dml.rs`).
use super::*;

impl<'a> CatalogTxn<'a> {
    pub(super) fn update_proc_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        let Some(mut f) = stored(&self.data().functions, oid, "function")? else { return Ok(false) };
        match name {
            "provolatile" => {
                f.volatility = match character(value)? {
                    b'i' => FuncVolatility::Immutable,
                    b's' => FuncVolatility::Stable,
                    b'v' => FuncVolatility::Volatile,
                    _ => return Err(refused("a volatility that is none of i, s and v")),
                }
            }
            "proisstrict" => f.strict = boolean(value)?,
            "prosecdef" => f.security_definer = boolean(value)?,
            "proleakproof" => f.leakproof = boolean(value)?,
            "proparallel" => match character(value)? {
                c @ (b's' | b'r' | b'u') => f.parallel = c,
                _ => return Err(refused("a parallel marking that is none of s, r and u")),
            },
            "procost" => f.cost = float4(value)?,
            "prorows" => f.rows = float4(value)?,
            "prosrc" if f.sql_body.is_none() => f.body = text(value)?,
            "proacl" => f.acl = self.acl_value(value)?,
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_proc"))),
        }
        self.put(CatalogObject::Function(f))?;
        Ok(true)
    }

    pub(super) fn update_type_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        let Some(mut t) = stored(&self.data().types, oid, "type")? else {
            let data = self.data();
            let derived = data.relations.values().any(|r| r.rowtype == oid || r.array_type == oid)
                || data.types.values().any(|t| t.array_type == oid);
            return match derived {
                true => Err(refused("updating the pg_type row of a row type or array type")),
                false => Ok(false),
            };
        };
        match name {
            "typacl" => t.acl = self.acl_value(value)?,
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_type"))),
        }
        self.put(CatalogObject::Type(t))?;
        Ok(true)
    }

    pub(super) fn update_index_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        let Some(mut i) = stored(&self.data().indexes, oid, "index")? else { return Ok(false) };
        match name {
            "indisvalid" => i.valid = boolean(value)?,
            "indisclustered" => i.clustered = boolean(value)?,
            "indisreplident" => i.replident = boolean(value)?,
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_index"))),
        }
        self.put(CatalogObject::Index(i))?;
        Ok(true)
    }

    pub(super) fn update_constraint_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        let Some(mut c) = stored(&self.data().constraints, oid, "constraint")? else { return Ok(false) };
        match name {
            "convalidated" => c.validated = boolean(value)?,
            "condeferrable" => c.deferrable = boolean(value)?,
            "condeferred" => c.initially_deferred = boolean(value)?,
            "conislocal" => c.is_local = boolean(value)?,
            "coninhcount" => c.inh_count = int2(value)?,
            "connoinherit" => c.no_inherit = boolean(value)?,
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_constraint"))),
        }
        self.put(CatalogObject::Constraint(c))?;
        Ok(true)
    }

    pub(super) fn update_operator_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        let Some(ExtObject::Operator(mut o)) = self.ext_object(oid) else {
            return match oid < pgarbor_common::FIRST_NORMAL_OID {
                true => Err(refused("updating a built-in operator")),
                false => Ok(false),
            };
        };
        match name {
            "oprcanmerge" => o.can_merge = boolean(value)?,
            "oprcanhash" => o.can_hash = boolean(value)?,
            "oprcom" | "oprnegate" => {
                let other = oid_of(value)?;
                if other != 0 && !matches!(self.ext_object(other), Some(ExtObject::Operator(_))) {
                    return Err(refused("a commutator or negator that is no user operator"));
                }
                match name {
                    "oprcom" => o.commutator = other,
                    _ => o.negator = other,
                }
            }
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_operator"))),
        }
        self.put_ext(ExtObject::Operator(o))?;
        Ok(true)
    }

    pub(super) fn update_opclass_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        let Some(ExtObject::OpClass(mut c)) = self.ext_object(oid) else {
            return match oid < pgarbor_common::FIRST_NORMAL_OID {
                true => Err(refused("updating a built-in operator class")),
                false => Ok(false),
            };
        };
        match name {
            "opcdefault" => c.is_default = boolean(value)?,
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_opclass"))),
        }
        self.put_ext(ExtObject::OpClass(c))?;
        Ok(true)
    }

    pub(super) fn update_database_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        if name == "datacl" {
            return self.set_database_acl(oid, value);
        }
        if self.snapshot()?.database(oid).is_none() {
            return Ok(false);
        }
        self.update_database(oid, |db| {
            match name {
                "datconnlimit" => db.conn_limit = int4(value)?,
                "datallowconn" => db.allow_conn = boolean(value)?,
                "datistemplate" => db.is_template = boolean(value)?,
                _ => return Err(refused(format_args!("updating \"{name}\" in pg_database"))),
            }
            Ok(())
        })?;
        Ok(true)
    }

    pub(super) fn update_authid_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        let Some(mut r) = stored(&self.data().roles, oid, "role")? else { return Ok(false) };
        match name {
            "rolsuper" => r.superuser = boolean(value)?,
            "rolinherit" => r.inherit = boolean(value)?,
            "rolcreaterole" => r.create_role = boolean(value)?,
            "rolcreatedb" => r.create_db = boolean(value)?,
            "rolcanlogin" => r.can_login = boolean(value)?,
            "rolreplication" => r.replication = boolean(value)?,
            "rolbypassrls" => r.bypass_rls = boolean(value)?,
            "rolconnlimit" => r.conn_limit = int4(value)?,
            "rolvaliduntil" => {
                r.valid_until = match value {
                    Datum::Null => None,
                    Datum::TimestampTz(t) => Some(*t),
                    _ => return Err(bad_row()),
                }
            }
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_authid"))),
        }
        self.put(CatalogObject::Role(r))?;
        Ok(true)
    }

    pub(super) fn update_namespace_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        let Some(mut n) = stored(&self.data().namespaces, oid, "schema")? else { return Ok(false) };
        match name {
            "nspacl" => n.acl = self.acl_value(value)?,
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_namespace"))),
        }
        self.put(CatalogObject::Namespace(n))?;
        Ok(true)
    }

    pub(super) fn write_depend_row(&mut self, catalog: Oid, write: RowWrite<'_>) -> Result<bool> {
        let mut edits = self.snapshot()?.depend_edits().cloned().unwrap_or_default();
        if edits.oid == 0 {
            edits.oid = self.new_oid()?;
        }
        let (old, new) = match write {
            RowWrite::Insert(new) => (None, Some(new)),
            RowWrite::Update { old, new, .. } => (Some(old), Some(new)),
            RowWrite::Delete(old) => (Some(old), None),
        };
        for row in old.iter().chain(&new) {
            if row.iter().any(Datum::is_null) {
                return Err(refused("a NULL in pg_depend or pg_shdepend"));
            }
        }
        if catalog == relid::PG_DEPEND {
            let read = |row: &[Datum]| -> Result<DependRow> {
                let v = |name| value_of(catalog, row, name);
                Ok(DependRow {
                    classid: oid_of(v("classid")?)?,
                    objid: oid_of(v("objid")?)?,
                    objsubid: int4(v("objsubid")?)?,
                    refclassid: oid_of(v("refclassid")?)?,
                    refobjid: oid_of(v("refobjid")?)?,
                    refobjsubid: int4(v("refobjsubid")?)?,
                    deptype: character(v("deptype")?)?,
                })
            };
            if let Some(row) = old {
                let row = read(row)?;
                edits.added.retain(|r| *r != row);
                edits.removed.insert(row);
            }
            if let Some(row) = new {
                let row = read(row)?;
                self.check_depend_end(row.classid, row.objid)?;
                self.check_depend_end(row.refclassid, row.refobjid)?;
                if crate::depend::dep_type(row.deptype).is_none() {
                    return Err(refused("a deptype that PostgreSQL does not have"));
                }
                edits.added.push(row);
            }
        } else {
            let read = |row: &[Datum]| -> Result<SharedDependRow> {
                let v = |name| value_of(catalog, row, name);
                Ok(SharedDependRow {
                    dbid: oid_of(v("dbid")?)?,
                    classid: oid_of(v("classid")?)?,
                    objid: oid_of(v("objid")?)?,
                    objsubid: int4(v("objsubid")?)?,
                    refclassid: oid_of(v("refclassid")?)?,
                    refobjid: oid_of(v("refobjid")?)?,
                    deptype: character(v("deptype")?)?,
                })
            };
            if let Some(row) = old {
                let row = read(row)?;
                edits.shared_added.retain(|r| *r != row);
                edits.shared_removed.insert(row);
            }
            if let Some(row) = new {
                let row = read(row)?;
                self.check_depend_end(row.classid, row.objid)?;
                self.check_depend_end(row.refclassid, row.refobjid)?;
                if !matches!(row.deptype, b'o' | b'a' | b'r' | b't' | b'i') {
                    return Err(refused("a deptype that PostgreSQL does not have"));
                }
                edits.shared_added.push(row);
            }
        }
        self.put_ext(ExtObject::DependEdits(edits))?;
        Ok(true)
    }

    /// One end of an inserted dependency must be an object that is there, so that DROP can name it.
    fn check_depend_end(&mut self, classid: Oid, objid: Oid) -> Result<()> {
        let env = self.env()?;
        let class = match classid {
            class_oid::PG_REWRITE if env.snapshot().relation(objid).is_some_and(|r| r.view.is_some()) => {
                Some(ObjClass::Relation)
            }
            other => ObjClass::from_classid(other),
        };
        let found = match class {
            Some(class) => crate::describe::describe(&env, &ObjectAddress::new(class, objid))?.is_some(),
            None => false,
        };
        if found {
            Ok(())
        } else {
            Err(refused(format_args!("a dependency on or of an object that does not exist (class {classid}, OID {objid})")))
        }
    }

    /// The object `oid` is dropped, or its dependencies are recorded anew: what was written about them goes.
    pub(crate) fn forget_dependency_edits(&mut self, oid: Oid, referenced_too: bool) -> Result<()> {
        let Some(edits) = self.data().ext.values().find_map(|o| match o {
            ExtObject::DependEdits(e) => Some(e),
            _ => None,
        }) else {
            return Ok(());
        };
        let gone = |objid: Oid, refobjid: Oid| objid == oid || referenced_too && refobjid == oid;
        let mut new = edits.clone();
        new.removed.retain(|r| !gone(r.objid, r.refobjid));
        new.added.retain(|r| !gone(r.objid, r.refobjid));
        new.shared_removed.retain(|r| !gone(r.objid, r.refobjid));
        new.shared_added.retain(|r| !gone(r.objid, r.refobjid));
        if new != *edits {
            self.put_ext(ExtObject::DependEdits(new))?;
        }
        Ok(())
    }
}
