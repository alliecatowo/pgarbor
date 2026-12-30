use super::*;

impl CatalogEnv {
    /// reg* input lookup (module docs).
    // CONTRACT
    pub fn reg_lookup_impl(&self, kind: RegKind, name: &str) -> Result<Option<Oid>> {
        match kind {
            RegKind::Class => {
                let names = parse_names(name, self.database_text().encoding)?;
                let (schema, rel) = match names.len() {
                    1 | 2 => schema_and_name(&names)?,
                    3 => {
                        let db = self.snapshot().database(self.database()).map(|d| d.name.as_str());
                        if db == Some(names[0].as_str()) {
                            (Some(names[1].as_str()), names[2].as_str())
                        } else {
                            let message = format!("cross-database references are not implemented: \"{}\"", names.join("."));
                            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message));
                        }
                    }
                    _ => {
                        let message = format!("improper relation name (too many dotted names): {}", names.join("."));
                        return Err(PgError::new(SqlState::SYNTAX_ERROR, message));
                    }
                };
                if let Some(found) = self.lookup_class(schema, rel)? {
                    return Ok(Some(found.oid()));
                }
                let pending = self.pending.get().filter(|(ns, pending)| {
                    let named = |s: &str| self.snapshot().namespace(*ns).is_some_and(|n| n.name == s);
                    pending == rel && schema.is_none_or(named)
                });
                Ok(pending.map(|_| crate::pending::PENDING_RELATION))
            }
            RegKind::Type => match parse_type_string(self, name) {
                Ok(t) => Ok(Some(t.oid)),
                Err(e) if e.sqlstate == SqlState::UNDEFINED_OBJECT => Ok(None),
                Err(e) => Err(e),
            },
            RegKind::Proc => {
                let names = parse_names(name, self.database_text().encoding)?;
                let (schema, f) = self.schema_and_name(&names)?;
                let cands = match self.function_candidates(schema, f) {
                    Ok(c) => c,
                    Err(e) if e.sqlstate == SqlState(*b"3F000") => return Ok(None),
                    Err(e) => return Err(e),
                };
                match cands.len() {
                    0 => Ok(None),
                    1 => Ok(Some(cands[0].oid)),
                    _ => Err(PgError::new(
                        SqlState::AMBIGUOUS_FUNCTION,
                        format!("more than one function named \"{}\"", names.join(".")),
                    )),
                }
            }
            RegKind::Procedure => {
                let (names, args) = split_name_and_args(name, false, self.database_text().encoding)?;
                let (schema, f) = self.schema_and_name(&names)?;
                let mut argtypes: Vec<Oid> = Vec::with_capacity(args.len());
                for a in args.iter().flatten() {
                    argtypes.push(parse_type_string(self, a)?.oid);
                }
                let cands = match self.function_candidates(schema, f) {
                    Ok(c) => c,
                    Err(e) if e.sqlstate == SqlState(*b"3F000") => return Ok(None),
                    Err(e) => return Err(e),
                };
                Ok(cands.iter().filter(|c| c.arg_types == argtypes).min_by_key(|c| c.path_pos).map(|c| c.oid))
            }
            RegKind::Oper => {
                let names = parse_names(name, self.database_text().encoding)?;
                let (schema, op) = self.schema_and_name(&names)?;
                // Builtin and user operators along the path (amendment pgarbor-catalog-09).
                let found: Vec<Oid> = match self.operator_candidates(schema, op) {
                    Ok(c) => c.into_iter().map(|c| c.oid).collect(),
                    Err(e) if e.sqlstate == SqlState::INVALID_SCHEMA_NAME => return Ok(None),
                    Err(e) => return Err(e),
                };
                match found.len() {
                    0 => Ok(None),
                    1 => Ok(Some(found[0])),
                    _ => Err(PgError::new(
                        SqlState::AMBIGUOUS_FUNCTION,
                        format!("more than one operator named {name}"),
                    )),
                }
            }
            RegKind::Operator => {
                let (names, args) = split_name_and_args(name, true, self.database_text().encoding)?;
                let (schema, op) = self.schema_and_name(&names)?;
                // PG parses every argument type before it counts them.
                let mut ids: Vec<Oid> = Vec::with_capacity(args.len());
                for a in &args {
                    ids.push(match a {
                        Some(a) => parse_type_string(self, a)?.oid,
                        None => 0,
                    });
                }
                if args.len() == 1 {
                    return Err(PgError::new(SqlState(*b"42P02"), "missing argument")
                        .with_hint("Use NONE to denote the missing argument of a unary operator."));
                }
                let Ok(ids) = <[Oid; 2]>::try_from(ids) else {
                    return Err(PgError::new(SqlState(*b"54023"), "too many arguments"));
                };
                match self.lookup_operator(schema, op, ids[0], ids[1]) {
                    Ok(o) => Ok(o),
                    Err(e) if e.sqlstate == SqlState::INVALID_SCHEMA_NAME => Ok(None),
                    Err(e) => Err(e),
                }
            }
            RegKind::Namespace => {
                let names = parse_names(name, self.database_text().encoding)?;
                if names.len() != 1 {
                    return Err(invalid_name_syntax());
                }
                Ok(self.lookup_namespace(&names[0]))
            }
            RegKind::Role => {
                let names = parse_names(name, self.database_text().encoding)?;
                if names.len() != 1 {
                    return Err(invalid_name_syntax());
                }
                Ok(self.snapshot().role_by_name(&names[0]).map(|r| r.oid))
            }
            RegKind::Collation => {
                let names = parse_names(name, self.database_text().encoding)?;
                let (schema, c) = self.schema_and_name(&names)?;
                match self.collation_oid(schema, c) {
                    Ok(o) => Ok(Some(o)),
                    Err(e) if e.sqlstate == SqlState::UNDEFINED_OBJECT || e.sqlstate == SqlState(*b"3F000") => {
                        Ok(None)
                    }
                    Err(e) => Err(e),
                }
            }
            RegKind::Config | RegKind::Dictionary => {
                let names = parse_names(name, self.database_text().encoding)?;
                let (schema, object) = self.schema_and_name(&names)?;
                let name = crate::ddl::ext_spec::QName::new(schema.map(str::to_string), object.to_string());
                let found = if matches!(kind, RegKind::Config) {
                    self.lookup_ts_config(&name).map(|c| c.map(|c| c.oid))
                } else {
                    self.lookup_ts_dict(&name).map(|d| d.map(|d| d.oid))
                };
                match found {
                    Err(e) if e.sqlstate == SqlState::INVALID_SCHEMA_NAME => Ok(None),
                    other => other,
                }
            }
        }
    }

    /// reg* output name (module docs).
    // CONTRACT
    pub fn reg_name_impl(&self, kind: RegKind, oid: Oid) -> Result<Option<String>> {
        match kind {
            RegKind::Class => {
                if let Some((ns, name)) = self.pending.get().filter(|_| oid == crate::pending::PENDING_RELATION) {
                    let quoted = pgarbor_types::text::format::quote_identifier(&name)?;
                    return Ok(Some(match self.schema_qualifier(ns, &name, true)? {
                        Some(schema) => {
                            format!("{}.{}", pgarbor_types::text::format::quote_identifier(&schema)?, quoted)
                        }
                        None => quoted,
                    }));
                }
                if self.snapshot().class(oid).is_none() {
                    return Ok(None);
                }
                Ok(Some(self.qualified_class_name(oid)?))
            }
            RegKind::Type => {
                if self.type_info(oid).is_none() {
                    return Ok(None);
                }
                Ok(Some(display_name(self, oid)))
            }
            RegKind::Proc => {
                let Some((name, ns, _)) = self.routine_identity(oid) else {
                    return Ok(None);
                };
                // As regprocout: the bare name only when it alone would be read back as this routine.
                let only = matches!(self.function_candidates(None, &name)?.as_slice(), [c] if c.oid == oid);
                Ok(Some(self.qualified_if_invisible(ns, &name, only)?))
            }
            RegKind::Procedure => {
                let Some((name, ns, args)) = self.routine_identity(oid) else {
                    return Ok(None);
                };
                let vis = self.function_is_visible(oid)?;
                let mut out = self.qualified_if_invisible(ns, &name, vis)?;
                out.push('(');
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&display_name(self, *a));
                }
                out.push(')');
                Ok(Some(out))
            }
            RegKind::Oper => Ok(self.format_oper_name(oid)),
            RegKind::Operator if builtin_operator(oid).is_none() => Ok(self.format_operator(oid)),
            RegKind::Operator => {
                let Some(o) = builtin_operator(oid) else {
                    return Ok(None);
                };
                let mut out = String::from(o.name);
                out.push('(');
                if o.left != 0 {
                    out.push_str(&display_name(self, o.left));
                } else {
                    out.push_str("NONE");
                }
                out.push(',');
                if o.right != 0 {
                    out.push_str(&display_name(self, o.right));
                } else {
                    out.push_str("NONE");
                }
                out.push(')');
                Ok(Some(out))
            }
            RegKind::Namespace => match self.namespace_name_of(oid) {
                Some(n) => Ok(Some(quote_identifier(&n)?)),
                None => Ok(None),
            },
            RegKind::Role => match self.role_name_of(oid) {
                Some(n) => Ok(Some(quote_identifier(&n)?)),
                None => Ok(None),
            },
            RegKind::Collation => Ok(self.format_collation(oid)),
            RegKind::Config => match self.ts_config_by_oid(oid) {
                Some(c) => {
                    let visible = self.ts_config_is_visible(oid)?;
                    Ok(Some(self.qualified_if_invisible(c.namespace, &c.name, visible)?))
                }
                None => Ok(None),
            },
            RegKind::Dictionary => match self.ts_dict_by_oid(oid) {
                Some(d) => {
                    let visible = self.ts_dict_is_visible(oid)?;
                    Ok(Some(self.qualified_if_invisible(d.namespace, &d.name, visible)?))
                }
                None => Ok(None),
            },
        }
    }
}

impl CatalogEnv {
    fn open_collation_uncached(&self, oid: Oid) -> Result<Option<Arc<TextCollation>>> {
        let info = self
            .collation_info(oid)
            .ok_or_else(|| PgError::internal(format!("cache lookup failed for collation {oid}")))?;
        let (locale, rules) = match info.provider {
            b'i' => (info.locale, info.icu_rules),
            b'd' => match self.snapshot().database(self.database()) {
                Some(db) if db.locale_provider == b'i' => (db.locale.clone(), db.icu_rules.clone()),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let locale = locale.ok_or_else(|| PgError::internal("ICU collation without a locale"))?;
        TextCollation::open(&locale, rules.as_deref(), info.deterministic).map(Some)
    }

    pub(crate) fn read_database_text(&self) -> DatabaseText {
        match self.snapshot().database(self.database()) {
            Some(db) => DatabaseText {
                encoding: db.encoding,
                ctype: provider_ctype(db.locale_provider, db.locale.as_deref(), Some(&db.ctype)),
                lc_ctype: provider_ctype(b'c', None, Some(&db.ctype)),
                icu: db.locale_provider == b'i',
            },
            None => DatabaseText::default(),
        }
    }

    /// Whether `collation` orders text by an ICU locale. Every other collation is in code point order.
    pub fn is_icu_collation(&self, collation: Oid) -> bool {
        match collation {
            0 => false,
            pgarbor_types::oids::DEFAULT_COLLATION => self.database_text().icu,
            c => self.collation_info(c).is_some_and(|c| c.provider == b'i'),
        }
    }
}

/// How a collation of `provider` with these names classifies characters.
fn provider_ctype(provider: u8, locale: Option<&str>, ctype: Option<&str>) -> Ctype {
    match (provider, locale, ctype) {
        (b'i', ..) | (b'b', Some("PG_UNICODE_FAST"), _) => Ctype::UnicodeFull,
        (b'b', Some("C"), _) | (b'c', _, Some("C" | "POSIX")) => Ctype::Ascii,
        _ => Ctype::Unicode,
    }
}

impl CatalogEnv {
    /// The explicit cast that `CREATE TYPE .. AS RANGE` makes from the range to its multirange: the multirange
    /// constructor that takes one range.
    fn range_to_multirange(&self, source: Oid, target: Oid) -> Option<StoredCast> {
        let range = self.range_def(source).filter(|r| r.multirange == target)?;
        let TypeDef::Multirange { constructors, .. } = &self.snapshot().type_obj(range.multirange)?.def else { return None };
        let snap = self.snapshot();
        let takes_one = |f: &Oid| snap.function(*f).is_some_and(|f| f.in_arg_types() == [source]);
        let func = constructors.iter().copied().find(takes_one)?;
        Some(StoredCast { source, target, func, context: b'e', method: b'f' })
    }
}

impl TypeEnv for CatalogEnv {
    fn typmod_like(&self, oid: Oid) -> Oid {
        let user = self.snapshot().type_obj(oid);
        match user.map(|t| &t.def) {
            Some(TypeDef::Base(b)) if b.typmod_in != 0 => crate::ddl::base_type::modifiers_of(b.typmod_in).unwrap_or(oid),
            _ => oid,
        }
    }

    fn text_order(&self) -> TextOrder<'_> {
        match self.database_text().encoding {
            // The order of the code points is the order of the bytes.
            UTF8 | LATIN1 | SQL_ASCII => TextOrder::CodePoint,
            encoding => TextOrder::Bytes(encoding),
        }
    }
    fn database_text(&self) -> DatabaseText {
        self.collations.database_text(|| self.read_database_text())
    }
    fn collation_name(&self, oid: Oid) -> Option<String> {
        self.format_collation(oid)
    }
    fn collation_ctype(&self, oid: Oid) -> Ctype {
        let info = self.collation_info(oid);
        info.map_or(Ctype::Unicode, |c| provider_ctype(c.provider, c.locale.as_deref(), c.ctype.as_deref()))
    }
    fn open_collation(&self, oid: Oid) -> Result<Option<Arc<TextCollation>>> {
        self.collations.get(oid, || self.open_collation_uncached(oid))
    }
    fn record_shapes(&self) -> &pgarbor_types::anon_record::RecordShapes {
        &self.record_shapes
    }

    fn type_info(&self, oid: Oid) -> Option<TypeInfo> {
        if let Some(t) = registry::lookup_type(oid) {
            return Some(TypeInfo::from(t));
        }
        self.user_type_info(oid).ok().flatten()
    }
    fn type_order(&self, oid: Oid) -> Option<pgarbor_types::contrib::Order> {
        self.snapshot().type_order(oid)
    }
    fn type_by_name(&self, schema: Option<&str>, typname: &str) -> Option<Oid> {
        self.lookup_type(schema, typname).ok().flatten()
    }
    fn type_by_name_checked(&self, schema: Option<&str>, typname: &str) -> Result<Option<Oid>> {
        self.lookup_type(schema, typname)
    }
    fn enum_labels(&self, oid: Oid) -> Option<Arc<[EnumLabel]>> {
        self.enum_labels_of(oid).ok().flatten()
    }
    fn enum_label_is_uncommitted(&self, enum_oid: Oid, label_oid: Oid) -> bool {
        // A type absent from the committed catalog was created by this transaction: its labels are
        // usable at once (PG only tracks values added to pre-existing types).
        match self.committed().and_then(|c| c.type_obj(enum_oid)).map(|t| &t.def) {
            Some(TypeDef::Enum { labels }) => !labels.iter().any(|l| l.oid == label_oid),
            _ => false,
        }
    }
    fn composite_fields(&self, type_oid: Oid) -> Option<Arc<[CompositeField]>> {
        self.composite_fields_of(type_oid).ok().flatten()
    }
    fn row_version(&self, type_oid: Oid, attnum: usize) -> Option<RowTypeVersion> {
        let Some(UserTypeRef::RowType(relid)) = self.snapshot().user_type(type_oid) else {
            // The relations of the system are not versioned.
            let fields = self.composite_fields(type_oid)?;
            return Some(RowTypeVersion { natts: fields.len(), version: 0 });
        };
        let columns = &self.snapshot().relation(relid)?.columns;
        let version = columns.get(attnum.wrapping_sub(1)).or(columns.last()).map_or(0, |c| c.version);
        Some(RowTypeVersion { natts: columns.len(), version })
    }
    fn rowtype_inherits(&self, child: Oid, parent: Oid) -> bool {
        let snap = self.snapshot();
        // A typed table's row is also a row of its type (PG `typeIsOfTypedTable`).
        if snap.user_relations().into_iter().any(|r| r.rowtype == child && r.of_type == Some(parent)) {
            return true;
        }
        // Upward from the child: the planner asks for each partition of a table, and finding the children of a
        // relation reads them all.
        snap.user_relations().find(|r| r.rowtype == child).is_some_and(|r| snap.inherits_rowtype(r.oid, parent))
    }
    fn range_info(&self, oid: Oid) -> Option<RangeInfo> {
        if let Some(r) = pgarbor_types::range::builtin_range_info(oid) {
            return Some(r);
        }
        let r = self.range_def(oid)?;
        Some(RangeInfo {
            range: oid,
            subtype: r.subtype,
            multirange: r.multirange,
            collation: r.collation,
            subopc: r.opclass,
            canonical: self.internal_symbol(r.canonical).and_then(Canonical::of_symbol),
            subdiff: r.subdiff,
        })
    }
    fn range_of_multirange(&self, oid: Oid) -> Option<Oid> {
        if let Some(r) = pgarbor_types::range::builtin_range_of_multirange(oid) {
            return Some(r);
        }
        match self.snapshot().type_obj(oid).map(|t| &t.def) {
            Some(TypeDef::Multirange { range, .. }) => Some(*range),
            _ => None,
        }
    }
    fn user_cast(&self, source: Oid, target: Oid) -> Option<pgarbor_types::catalog_data::BuiltinCast> {
        use pgarbor_types::catalog_data::{BuiltinCast, CastContext, CastMethod};
        let (oid, c) = match self.stored_casts.find(source, target) {
            Some(c) => (0, c),
            None => match self.snapshot().user_casts().find(|c| c.source == source && c.target == target) {
                Some(c) => (c.oid, StoredCast { source, target, func: c.func, context: c.context, method: c.method }),
                None => (0, self.range_to_multirange(source, target)?),
            },
        };
        Some(BuiltinCast {
            oid,
            source: c.source,
            target: c.target,
            func: c.func,
            context: match c.context {
                b'i' => CastContext::Implicit,
                b'a' => CastContext::Assignment,
                _ => CastContext::Explicit,
            },
            method: match c.method {
                b'f' => CastMethod::Function,
                b'b' => CastMethod::Binary,
                _ => CastMethod::InOut,
            },
        })
    }
    fn ts_config(&self, oid: Oid) -> Option<ConfigDef> {
        self.ts_config_by_oid(oid).map(|c| {
            let headline = self.ts_parser_by_oid(c.parser).is_some_and(|p| p.headline != 0);
            ConfigDef { mappings: c.mappings, headline }
        })
    }
    fn ts_dictionary(&self, oid: Oid) -> Result<Option<std::sync::Arc<pgarbor_types::tslex::Dictionary>>> {
        if self.ts_dict_by_oid(oid).is_none() {
            return Ok(None);
        }
        // The inherent method of the same name initializes the catalog row.
        self.ts_dictionary(oid).map(Some)
    }
    fn user_cast_function(&self, func: Oid) -> Option<(u8, pgarbor_types::catalog_data::Volatility)> {
        let f = self.snapshot().function(func)?;
        let nargs = u8::try_from(f.in_arg_types().len()).ok()?;
        Some((nargs.min(3), f.volatility.to_types()))
    }
    fn reg_lookup(&self, kind: RegKind, name: &str) -> Result<Option<Oid>> {
        self.reg_lookup_impl(kind, name)
    }
    fn reg_as_oid(&self) -> bool {
        self.reg_as_oid
    }
    fn knows_roles(&self) -> bool {
        true
    }
    fn reads_role_oids(&self) -> bool {
        self.reads_role_oids
    }
    fn reg_name(&self, kind: RegKind, oid: Oid) -> Option<String> {
        if let Some(mut seen) = self.reg_seen.as_ref().and_then(|seen| seen.lock().ok()) {
            seen.push((kind, oid));
        }
        self.reg_name_impl(kind, oid).ok().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;

    #[test]
    fn builtin_text_search_reg_names() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        assert_eq!(env.reg_lookup_impl(RegKind::Config, "English")?, Some(13248));
        assert_eq!(env.reg_lookup_impl(RegKind::Config, "postgres.pg_catalog.english")?, Some(13248));
        assert_eq!(env.reg_lookup_impl(RegKind::Dictionary, r#""pg_catalog"."simple""#)?, Some(3765));
        assert_eq!(env.reg_name_impl(RegKind::Config, 13248)?.as_deref(), Some("english"));
        assert_eq!(env.reg_name_impl(RegKind::Dictionary, 13247)?.as_deref(), Some("english_stem"));
        assert_eq!(env.reg_lookup_impl(RegKind::Config, r#""English""#)?, None);
        assert_eq!(env.reg_lookup_impl(RegKind::Dictionary, "public.simple")?, None);
        assert_eq!(env.reg_lookup_impl(RegKind::Dictionary, "english")?, None);
        assert_eq!(env.reg_name_impl(RegKind::Dictionary, 13248)?, None);
        assert_eq!(
            env.reg_lookup_impl(RegKind::Config, "otherdb.pg_catalog.english").unwrap_err().sqlstate,
            SqlState::FEATURE_NOT_SUPPORTED,
        );
        Ok(())
    }

    #[test]
    fn split_names() {
        assert_eq!(split_qualified("public.t", 6).unwrap(), vec!["public", "t"]);
        assert_eq!(split_qualified("\"Mixed\"", 6).unwrap(), vec!["Mixed"]);
        assert_eq!(split_qualified("  A . \"b.c\" ", 6).unwrap(), vec!["a", "b.c"]);
        assert_eq!(split_qualified("\"a\"\"b\"", 6).unwrap(), vec!["a\"b"]);
        assert!(split_qualified("", 6).is_none());
        assert!(split_qualified("a.", 6).is_none());
        assert!(split_qualified(".a", 6).is_none());
        assert!(split_qualified("\"abc", 6).is_none());
        assert!(split_qualified("a b", 6).is_none());
    }

    #[test]
    fn name_and_args() {
        let (n, a) = split_name_and_args("f(integer, numeric(10,2), text[])", false, 6).unwrap();
        assert_eq!(n, vec!["f"]);
        assert_eq!(a.len(), 3);
        assert_eq!(a[1].as_deref(), Some("numeric(10,2)"));
        let (_, a) = split_name_and_args("-(NONE,integer)", true, 6).unwrap();
        assert_eq!(a[0], None);
        assert!(split_name_and_args("f", false, 6).is_err());
        assert!(split_name_and_args("f(integer", false, 6).is_err());
        assert!(split_name_and_args("f(integer,)", false, 6).is_err());
    }

    #[test]
    fn too_many_dotted_names() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let e = env.reg_lookup_impl(RegKind::Class, "a.b.c.d").unwrap_err();
        assert!(e.sqlstate == SqlState::SYNTAX_ERROR);
        assert_eq!(e.message, "improper relation name (too many dotted names): a.b.c.d");
        Ok(())
    }

    #[test]
    fn builtin_composite_fields() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let f = env.composite_fields_of(83)?.expect("pg_class rowtype");
        assert_eq!(f.len(), 34);
        assert_eq!(f[0].name, "oid");
        assert!(env.composite_fields_of(23)?.is_none());
        Ok(())
    }

    #[test]
    fn documented_reg_names_round_trip_through_type_env() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        for (kind, name, oid) in [
            (RegKind::Namespace, "pg_catalog", 11),
            (RegKind::Config, "english", 13248),
            (RegKind::Dictionary, "simple", 3765),
            (RegKind::Collation, r#""POSIX""#, 951),
            (RegKind::Role, "pg_monitor", 3373),
        ] {
            assert_eq!(env.reg_lookup(kind, name)?, Some(oid), "{name}");
            assert_eq!(env.reg_name(kind, oid).as_deref(), Some(name), "{name}");
        }
        assert_eq!(env.reg_lookup(RegKind::Collation, "POSIX")?, None);
        assert_eq!(env.reg_lookup(RegKind::Namespace, "pg_no_such_schema")?, None);
        Ok(())
    }

    #[test]
    fn reg_text_search_keeps_configuration_and_dictionary_oids_separate() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let config = env.reg_lookup_impl(RegKind::Config, "simple")?.expect("simple configuration");
        let dict = env.reg_lookup_impl(RegKind::Dictionary, "simple")?.expect("simple dictionary");
        assert_ne!(config, dict);
        for (kind, oid, other) in
            [(RegKind::Config, config, dict), (RegKind::Dictionary, dict, config)]
        {
            assert_eq!(env.reg_lookup_impl(kind, "PG_CATALOG.SIMPLE")?, Some(oid));
            assert_eq!(env.reg_lookup_impl(kind, r#"pg_catalog."Simple""#)?, None);
            assert_eq!(env.reg_lookup_impl(kind, "public.simple")?, None);
            assert_eq!(env.reg_name_impl(kind, oid)?.as_deref(), Some("simple"));
            assert_eq!(env.reg_name_impl(kind, other)?, None);
        }
        for (kind, name) in [(RegKind::Config, "english"), (RegKind::Dictionary, "english_stem")] {
            let oid = env.reg_lookup_impl(kind, name)?.expect("built-in text search object");
            assert_eq!(env.reg_name_impl(kind, oid)?.as_deref(), Some(name));
        }
        assert_eq!(env.reg_lookup_impl(RegKind::Dictionary, "english")?, None);
        assert_eq!(env.reg_lookup_impl(RegKind::Config, "english_stem")?, None);
        Ok(())
    }

    #[test]
    fn reg_namespace_role_and_oper() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let pg_catalog = env.reg_lookup_impl(RegKind::Namespace, "pg_catalog")?.expect("pg_catalog");
        assert_eq!(env.reg_name_impl(RegKind::Namespace, pg_catalog)?.as_deref(), Some("pg_catalog"));
        assert_eq!(env.reg_lookup_impl(RegKind::Namespace, "nosuch")?, None);
        assert_eq!(env.reg_lookup_impl(RegKind::Role, "nosuchrole")?, None);
        let op = env.reg_lookup_impl(RegKind::Operator, "+(integer,integer)")?.expect("int4pl op");
        assert_eq!(env.reg_name_impl(RegKind::Operator, op)?.as_deref(), Some("+(integer,integer)"));
        // regoperout: bare only when the name has exactly one candidate (`+` has many).
        assert_eq!(env.reg_name_impl(RegKind::Oper, op)?.as_deref(), Some("pg_catalog.+"));
        Ok(())
    }

    #[test]
    fn reg_class_roundtrip_builtin() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let oid = env.reg_lookup_impl(RegKind::Class, "pg_class")?.expect("pg_class");
        assert_eq!(oid, 1259);
        assert_eq!(env.reg_name_impl(RegKind::Class, oid)?.as_deref(), Some("pg_class"));
        assert_eq!(env.reg_lookup_impl(RegKind::Class, "no_such_rel")?, None);
        assert_eq!(env.reg_name_impl(RegKind::Class, 4_000_000)?, None);
        Ok(())
    }
}
