//! `CatalogSnapshot` accessors for extensibility objects, extracted from `ext`.
use super::*;
use crate::snapshot::{CatalogSnapshot, UserTypeRef};
use pgarbor_common::FIRST_NORMAL_OID;
use pgarbor_types::catalog_data::BuiltinProc;

// ------------------------------------------------------------------ snapshot accessors

impl CatalogSnapshot {
    /// User-defined access methods (`CREATE ACCESS METHOD`), by OID.
    pub fn user_access_methods(&self) -> Vec<AccessMethod> {
        let mut out: Vec<AccessMethod> = self
            .ext_objects()
            .filter_map(|e| match e {
                ExtObject::AccessMethod(a) => Some(a.clone()),
                _ => None,
            })
            .collect();
        out.sort_by_key(|a| a.oid);
        out
    }
    /// User-defined access method by (already folded) name.
    /// For a setting that names a catalog object (`default_table_access_method`,
    /// `default_tablespace`): what to report when the object is missing (PG's check hooks). A
    /// statement that only stores the value turns this into a notice.
    pub fn missing_setting_object(&self, name: &str, value: &str) -> Result<Option<String>> {
        if name.eq_ignore_ascii_case("default_tablespace") {
            let exists = value.is_empty() || self.tablespace_by_name(value).is_some();
            return Ok((!exists).then(|| format!("tablespace \"{value}\" does not exist")));
        }
        if !name.eq_ignore_ascii_case("default_table_access_method") || value == "heap" {
            return Ok(None);
        }
        if value.is_empty() {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid value for parameter \"default_table_access_method\": \"{value}\""),
            )
            .with_detail("\"default_table_access_method\" cannot be empty."));
        }
        let index = match self.user_access_method_by_name(value) {
            Some(am) => am.index,
            None if crate::builtin::ACCESS_METHODS.iter().any(|a| a.name == value) => true,
            None => return Ok(Some(format!("table access method \"{value}\" does not exist"))),
        };
        if index {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("access method \"{value}\" is not of type TABLE"),
            ));
        }
        Ok(None)
    }

    /// [`Self::missing_setting_object`] as `SET` reports it.
    pub fn check_setting_object(&self, name: &str, value: &str) -> Result<()> {
        let Some(missing) = self.missing_setting_object(name, value)? else { return Ok(()) };
        let mut detail: String = missing.chars().take(1).flat_map(char::to_uppercase).collect();
        detail.extend(missing.chars().skip(1));
        detail.push('.');
        Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid value for parameter \"{}\": \"{value}\"", name.to_ascii_lowercase()),
        )
        .with_detail(detail))
    }

    pub fn user_access_method_by_name(&self, name: &str) -> Option<AccessMethod> {
        self.user_access_methods().into_iter().find(|a| a.name == name)
    }
    /// Every persisted extensibility object, ordered by key OID.
    pub fn ext_objects(&self) -> impl Iterator<Item = &ExtObject> {
        self.data().ext.values()
    }
    pub fn user_operators(&self) -> impl Iterator<Item = &Operator> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::Operator(o) => Some(o),
            _ => None,
        })
    }
    pub fn user_operator(&self, oid: Oid) -> Option<&Operator> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::Operator(o)) => Some(o),
            _ => None,
        }
    }
    pub fn builtin_operator_link(&self, oid: Oid) -> Option<&BuiltinOperatorLink> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::BuiltinOperatorLink(l)) => Some(l),
            _ => None,
        }
    }
    pub fn builtin_operator_links(&self) -> impl Iterator<Item = &BuiltinOperatorLink> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::BuiltinOperatorLink(l) => Some(l),
            _ => None,
        })
    }
    pub fn aggregate_def(&self, fnoid: Oid) -> Option<&AggregateDef> {
        match self.data().ext.get(&fnoid) {
            Some(ExtObject::Aggregate(a)) => Some(a),
            _ => None,
        }
    }
    pub fn user_aggregates(&self) -> impl Iterator<Item = &AggregateDef> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::Aggregate(a) => Some(a),
            _ => None,
        })
    }
    pub fn user_opfamilies(&self) -> impl Iterator<Item = &OpFamily> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::OpFamily(f) => Some(f),
            _ => None,
        })
    }
    pub fn user_opfamily(&self, oid: Oid) -> Option<&OpFamily> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::OpFamily(f)) => Some(f),
            _ => None,
        }
    }
    pub fn user_opclasses(&self) -> impl Iterator<Item = &OpClass> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::OpClass(c) => Some(c),
            _ => None,
        })
    }
    pub fn user_opclass(&self, oid: Oid) -> Option<&OpClass> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::OpClass(c)) => Some(c),
            _ => None,
        }
    }
    /// The `pg_parameter_acl` row of a configuration parameter, by its [`crate::acl::parameter_acl_name`].
    pub fn parameter_acl(&self, name: &str) -> Option<&crate::model::ParameterAcl> {
        self.data().parameter_acls.values().find(|p| p.name == name)
    }

    /// `ALTER DEFAULT PRIVILEGES` entries.
    pub fn default_acls(&self) -> impl Iterator<Item = &crate::model::ext::DefaultAcl> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::DefaultAcl(d) => Some(d),
            _ => None,
        })
    }

    pub fn role_settings(&self) -> impl Iterator<Item = &crate::model::ext::RoleSetting> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::RoleSetting(s) => Some(s),
            _ => None,
        })
    }

    /// Event triggers, in the order they fire (by name).
    /// Every `pg_subscription` row, ordered by name.
    pub fn subscriptions(&self) -> Vec<&crate::model::ext::Subscription> {
        let mut rows: Vec<_> = self
            .data()
            .ext
            .values()
            .filter_map(|o| match o {
                ExtObject::Subscription(s) => Some(s),
                _ => None,
            })
            .collect();
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        rows
    }

    /// Every `pg_publication_rel` row, in OID order.
    pub fn publication_rels(&self) -> Vec<&crate::model::ext::PublicationRel> {
        let mut rows: Vec<_> = self
            .data()
            .ext
            .values()
            .filter_map(|o| match o {
                ExtObject::PublicationRel(p) => Some(p),
                _ => None,
            })
            .collect();
        rows.sort_by_key(|p| p.oid);
        rows
    }

    /// Every `pg_publication_namespace` row, in OID order.
    pub fn publication_schemas(&self) -> Vec<&crate::model::ext::PublicationSchema> {
        let mut rows: Vec<_> = self
            .data()
            .ext
            .values()
            .filter_map(|o| match o {
                ExtObject::PublicationSchema(p) => Some(p),
                _ => None,
            })
            .collect();
        rows.sort_by_key(|p| p.oid);
        rows
    }

    /// Every `pg_publication` row, ordered by name.
    pub fn publications(&self) -> Vec<&crate::model::ext::Publication> {
        let mut pubs: Vec<_> = self
            .ext_objects()
            .filter_map(|e| match e {
                ExtObject::Publication(p) => Some(p),
                _ => None,
            })
            .collect();
        pubs.sort_by(|a, b| a.name.cmp(&b.name));
        pubs
    }
    pub fn event_triggers(&self) -> impl Iterator<Item = &crate::model::ext::EventTrigger> {
        let mut triggers: Vec<_> = self
            .ext_objects()
            .filter_map(|e| match e {
                ExtObject::EventTrigger(t) => Some(t),
                _ => None,
            })
            .collect();
        triggers.sort_by(|a, b| a.name.cmp(&b.name));
        triggers.into_iter()
    }
    pub fn user_casts(&self) -> impl Iterator<Item = &CastDef> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::Cast(c) => Some(c),
            _ => None,
        })
    }
    pub fn user_cast(&self, oid: Oid) -> Option<&CastDef> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::Cast(c)) => Some(c),
            _ => None,
        }
    }
    pub fn user_conversions(&self) -> impl Iterator<Item = &Conversion> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::Conversion(c) => Some(c),
            _ => None,
        })
    }
    pub fn user_conversion(&self, oid: Oid) -> Option<&Conversion> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::Conversion(c)) => Some(c),
            _ => None,
        }
    }
    /// `proacl` of a built-in routine: as GRANT and REVOKE left it, else as initdb set it (None = the default).
    pub fn builtin_routine_acl(&self, oid: Oid) -> Option<Acl> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::BuiltinRoutineAcl(a)) => a.acl.clone(),
            _ => builtin::proc_acl::builtin_proc_acl(oid),
        }
    }
    /// The stored ACL of a built-in language or tablespace (None = the default).
    pub fn builtin_object_acl(&self, oid: Oid) -> Option<&Acl> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::BuiltinObjectAcl(a)) => Some(&a.acl),
            _ => None,
        }
    }
    /// The compiled-in routines of schema `ns` that this database did not drop.
    pub fn builtin_routines(&self, ns: Oid) -> impl Iterator<Item = &'static BuiltinProc> + '_ {
        catalog_data::PROCS
            .iter()
            .chain(catalog_data::PGARBOR_PROCS)
            .filter(move |p| p.namespace == ns && !self.builtin_dropped(p.oid))
    }
    /// `typacl` of a built-in type or of a relation's row type (None = the default).
    pub fn unstored_type_acl(&self, oid: Oid) -> Option<&Acl> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::TypeAcl(a)) => Some(&a.acl),
            _ => None,
        }
    }
    /// The type whose privileges govern the use of `oid` (PG `pg_type_aclmask`): an array's element type and a
    /// multirange's range type, else the type itself.
    pub fn privilege_type(&self, oid: Oid) -> Oid {
        let oid = match self.user_type(oid) {
            Some(UserTypeRef::TypeArray(elem)) => elem,
            Some(UserTypeRef::RowTypeArray(rel)) => self.relation(rel).map_or(oid, |r| r.rowtype),
            Some(_) => oid,
            None => match catalog_data::builtin_type(oid) {
                Some(t) if t.category == b'A' && t.elem != 0 => t.elem,
                _ => oid,
            },
        };
        match self.type_obj(oid).map(|t| &t.def) {
            Some(TypeDef::Multirange { range, .. }) => *range,
            Some(_) => oid,
            None => pgarbor_types::range::builtin_range_of_multirange(oid).unwrap_or(oid),
        }
    }
    /// `typname` of a type that is not an array.
    pub fn type_name(&self, oid: Oid) -> Option<String> {
        if let Some(t) = self.type_obj(oid) {
            return Some(t.name.clone());
        }
        match self.user_type(oid) {
            Some(UserTypeRef::RowType(rel)) => self.relation(rel).map(|r| r.name.clone()),
            Some(_) => None,
            None => catalog_data::builtin_type(oid).map(|t| t.name.to_string()),
        }
    }
    /// Owner and ACL (None = the default) of a type, or `None` when there is no such type.
    pub fn type_owner_acl(&self, oid: Oid) -> Option<(Oid, Option<&Acl>)> {
        if let Some(t) = self.type_obj(oid) {
            return Some((t.owner, t.acl.as_ref()));
        }
        let owner = match self.user_type(oid) {
            Some(UserTypeRef::RowType(rel) | UserTypeRef::RowTypeArray(rel)) => self.relation(rel)?.owner,
            Some(UserTypeRef::TypeArray(elem) | UserTypeRef::Type(elem)) => self.type_obj(elem)?.owner,
            None => catalog_data::builtin_type(oid).map(|_| builtin::BOOTSTRAP_SUPERUSER)?,
        };
        Some((owner, self.unstored_type_acl(oid)))
    }
    /// Built-in collations whose compiled-in row is current. ALTER COLLATION stores a changed one under its own
    /// OID, and it is then one of [`Self::user_collations`].
    pub fn builtin_collations(&self) -> impl Iterator<Item = &'static builtin::BuiltinCollation> + '_ {
        builtin::COLLATIONS.iter().filter(|c| self.user_collation(c.oid).is_none())
    }
    /// Collation by OID (built-in or user).
    pub fn collation_info(&self, oid: Oid) -> Option<CollInfo> {
        match self.user_collation(oid) {
            Some(c) => Some(coll_from_user(c)),
            None => builtin::builtin_collation(oid).map(coll_from_builtin),
        }
    }
    /// Every `pg_collation` row: unchanged built-in ones, then stored ones. Stored rows of built-in collations
    /// come last, where PostgreSQL's heap has the new version of an updated row.
    pub fn all_collations(&self) -> Vec<CollInfo> {
        let (changed, created): (Vec<&Collation>, Vec<&Collation>) =
            self.user_collations().partition(|c| c.oid < FIRST_NORMAL_OID);
        let stored = created.into_iter().chain(changed).map(coll_from_user);
        self.builtin_collations().map(coll_from_builtin).chain(stored).collect()
    }
    /// Built-in conversions whose compiled-in row is current (see [`Self::builtin_collations`]).
    pub(super) fn builtin_conversion_oids(&self) -> impl Iterator<Item = (Oid, &'static str)> + '_ {
        builtin::ext_rows::CONVERSIONS.iter().filter(|c| self.user_conversion(c.0).is_none()).map(|c| (c.0, c.1))
    }
    pub fn user_collations(&self) -> impl Iterator<Item = &Collation> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::Collation(c) => Some(c),
            _ => None,
        })
    }
    pub fn user_collation(&self, oid: Oid) -> Option<&Collation> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::Collation(c)) => Some(c),
            _ => None,
        }
    }
    /// How values of the extension base type `oid` compare: the comparison function of its default btree
    /// operator class.
    pub fn type_order(&self, oid: Oid) -> Option<pgarbor_types::contrib::Order> {
        let build = || {
            let classes = self.user_opclasses().filter(|c| c.is_default && c.method == crate::model::IndexMethod::Btree.am_oid());
            let order = |c: &OpClass| {
                let family = self.user_opfamily(c.family)?;
                let mut procs = family.procs.iter();
                let compare = procs.find(|p| p.procnum == 1 && p.lefttype == c.input_type && p.righttype == c.input_type)?;
                pgarbor_types::contrib::Order::from_symbol(&self.function(compare.proc)?.body)
            };
            classes.filter_map(|c| Some((c.input_type, order(c)?))).collect()
        };
        self.inner.type_orders.get_or_init(build).get(&oid).copied()
    }
    /// Whether this database dropped the compiled-in object `oid`.
    pub fn builtin_dropped(&self, oid: Oid) -> bool {
        matches!(self.data().ext.get(&oid), Some(ExtObject::DroppedBuiltin(_)))
    }
    /// The compiled-in extensions this database still has.
    pub fn builtin_extensions(&self) -> impl Iterator<Item = &'static builtin::BuiltinExtension> + '_ {
        builtin::EXTENSIONS.iter().filter(|e| !self.builtin_dropped(e.oid))
    }
    /// The version of the installed extension `name`.
    pub fn installed_extension_version(&self, name: &str) -> Option<&str> {
        let made = self.user_extensions().find(|e| e.name == name).map(|e| e.version.as_str());
        made.or_else(|| self.builtin_extensions().find(|e| e.name == name).map(|e| e.version))
    }
    pub fn user_extensions(&self) -> impl Iterator<Item = &Extension> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::Extension(x) => Some(x),
            _ => None,
        })
    }
    pub fn user_extension(&self, oid: Oid) -> Option<&Extension> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::Extension(x)) => Some(x),
            _ => None,
        }
    }
    /// Every `pg_language` row in OID order: the builtin ones, replaced by their stored row when it
    /// was altered, and the user languages.
    pub fn languages(&self) -> Vec<Language> {
        let mut out: Vec<Language> = builtin::LANGUAGES
            .iter()
            .filter(|l| !matches!(self.data().ext.get(&l.oid), Some(ExtObject::Language(_) | ExtObject::DroppedBuiltin(_))))
            .map(|l| builtin_language(l, self.builtin_object_acl(l.oid)))
            .collect();
        out.extend(self.ext_objects().filter_map(|e| match e {
            ExtObject::Language(l) => Some(l.clone()),
            _ => None,
        }));
        out.sort_by_key(|l| l.oid);
        out
    }
    pub fn language(&self, oid: Oid) -> Option<Language> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::Language(l)) => Some(l.clone()),
            Some(ExtObject::DroppedBuiltin(_)) => None,
            _ => {
                let builtin = builtin::LANGUAGES.iter().find(|l| l.oid == oid);
                builtin.map(|l| builtin_language(l, self.builtin_object_acl(oid)))
            }
        }
    }
    pub fn language_by_name(&self, name: &str) -> Option<Language> {
        self.languages().into_iter().find(|l| l.name == name)
    }
    pub fn transforms(&self) -> impl Iterator<Item = &Transform> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::Transform(t) => Some(t),
            _ => None,
        })
    }
    pub fn transform(&self, oid: Oid) -> Option<&Transform> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::Transform(t)) => Some(t),
            _ => None,
        }
    }
    /// The transform of a type in a language (`pg_transform_type_lang_index`).
    pub fn transform_for(&self, type_oid: Oid, language: Oid) -> Option<&Transform> {
        self.transforms().find(|t| t.type_oid == type_oid && t.language == language)
    }
    /// The extension an object is a member of (`pg_depend` deptype `e`).
    pub fn extension_member_of(&self, addr: &ObjectAddress) -> Option<Oid> {
        let whole = addr.whole();
        self.user_extensions().find(|e| e.members.contains(&whole)).map(|e| e.oid)
    }
    /// The operator family that holds `pg_amop` / `pg_amproc` row `oid`, if any.
    pub fn amop_owner(&self, oid: Oid) -> Option<(&OpFamily, bool)> {
        for f in self.user_opfamilies() {
            if f.operators.iter().any(|o| o.oid == oid) {
                return Some((f, true));
            }
            if f.procs.iter().any(|p| p.oid == oid) {
                return Some((f, false));
            }
        }
        None
    }
}
