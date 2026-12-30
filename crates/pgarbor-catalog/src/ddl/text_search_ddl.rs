//! Transactional DDL for text-search configurations, dictionaries, parsers, and templates
//! extracted from `text_search`.
use super::*;

impl CatalogTxn<'_> {
    pub fn create_ts_config(&mut self, name: &QName, defs: &[(String, TsOptionValue)]) -> Result<()> {
        let env = self.env()?;
        let ns = match &name.schema {
            Some(schema) => env.explicit_namespace_oid(schema)?,
            None => env.creation_namespace()?,
        };
        self.require_schema_create(ns)?;

        let mut parser = None;
        let mut copy = None;
        for (opt, value) in defs {
            if !matches!(opt.as_str(), "parser" | "copy") {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("text search configuration parameter \"{opt}\" not recognized"),
                ));
            }
            let value = match value {
                TsOptionValue::Name(name) => name,
                TsOptionValue::Missing => {
                    return Err(PgError::new(
                        SqlState::SYNTAX_ERROR,
                        format!("{opt} requires a parameter"),
                    ))
                }
                TsOptionValue::Invalid => {
                    return Err(PgError::new(
                        SqlState::SYNTAX_ERROR,
                        format!("argument of {opt} must be a name"),
                    ))
                }
            };
            if opt == "parser" {
                parser = Some(env.resolve_ts_parser(value)?);
            } else {
                copy = Some(
                    env.lookup_ts_config(value)?
                        .ok_or_else(|| missing("configuration", value))?,
                );
            }
        }
        let (parser, mappings) = match (parser, copy) {
            (Some(_), Some(_)) => {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    "cannot specify both PARSER and COPY options",
                ))
            }
            (Some(oid), None) => (oid, BTreeMap::new()),
            (None, Some(source)) => (source.parser, source.mappings),
            (None, None) => {
                return Err(PgError::new(
                    SqlState::INVALID_OBJECT_DEFINITION,
                    "text search parser is required",
                ))
            }
        };
        if env.ts_config_in_namespace(ns, &name.name).is_some() {
            return Err(errors::catalog_key_exists(
                "pg_ts_config",
                "pg_ts_config_cfgname_index",
                format!("Key (cfgname, cfgnamespace)=({}, {ns}) already exists.", name.name),
            ));
        }
        let oid = self.new_oid()?;
        self.put_ext(ExtObject::TsConfig(TsConfig {
            oid,
            name: name.name.clone(),
            namespace: ns,
            owner: self.current_user(),
            parser,
            mappings,
        }))?;
        self.record_created(address(oid));
        Ok(())
    }

    pub fn map_ts_config(&mut self, name: &QName, tokens: &[String], action: &TsMapping) -> Result<()> {
        let env = self.env()?;
        let mut config = env
            .lookup_ts_config(name)?
            .ok_or_else(|| missing("configuration", name))?;
        let addr = address(config.oid);
        self.require_owner(&addr)?;
        let tokens = token_ids(config.parser, tokens)?;
        let mut notices = Vec::new();
        match action {
            TsMapping::Drop { if_exists } => {
                for (token, id) in tokens {
                    if config.mappings.remove(&id).is_none() {
                        let message = format!("mapping for token type \"{token}\" does not exist");
                        if !if_exists {
                            return Err(PgError::new(SqlState::UNDEFINED_OBJECT, message));
                        }
                        notices.push(PgError::notice(format!("{message}, skipping")));
                    }
                }
            }
            TsMapping::Set {
                overwrite,
                dictionaries,
            } => {
                let chain = dictionaries
                    .iter()
                    .map(|d| Ok(env.resolve_ts_dict(d)?.oid))
                    .collect::<Result<Vec<_>>>()?;
                for (_, id) in tokens {
                    if !overwrite && config.mappings.contains_key(&id) {
                        return Err(errors::catalog_key_exists(
                            "pg_ts_config_map",
                            "pg_ts_config_map_index",
                            format!(
                                "Key (mapcfg, maptokentype, mapseqno)=({}, {id}, 1) already exists.",
                                config.oid
                            ),
                        ));
                    }
                    config.mappings.insert(id, chain.clone());
                }
            }
            TsMapping::Replace { old, new } => {
                let old = env.resolve_ts_dict(old)?.oid;
                let new = env.resolve_ts_dict(new)?.oid;
                for (token, chain) in &mut config.mappings {
                    if tokens.is_empty() || tokens.iter().any(|(_, id)| id == token) {
                        for dict in chain.iter_mut().filter(|d| **d == old) {
                            *dict = new;
                        }
                    }
                }
            }
        }
        let changed = env
            .ts_config_by_oid(config.oid)
            .is_some_and(|old| old.mappings != config.mappings);
        if changed {
            if addr.is_pinned() {
                return Err(PgError::unimplemented(
                    "CAT-EXT-TS",
                    "altering builtin text search configurations",
                ));
            }
            self.put_ext(ExtObject::TsConfig(config))?;
        }
        for notice in notices {
            self.notice(notice);
        }
        Ok(())
    }

    /// `ALTER TEXT SEARCH CONFIGURATION|DICTIONARY ... RENAME TO | SET SCHEMA | OWNER TO`, then have
    /// `rewriter` print the stored expressions that name the object again.
    // CONTRACT
    pub fn alter_ts_following(
        &mut self,
        stmt: &ExtDdl,
        rewriter: &dyn ExprRewriter,
    ) -> Result<()> {
        let before = self.env()?;
        let (addr, regtype) = match stmt {
            ExtDdl::AlterTsConfig { name, .. } => {
                let config = before.lookup_ts_config(name)?.ok_or_else(|| missing("configuration", name))?;
                (address(config.oid), "regconfig")
            }
            ExtDdl::AlterTsDictionary { name, .. } => {
                let dict = before.lookup_ts_dict(name)?.ok_or_else(|| missing("dictionary", name))?;
                (ObjectAddress::new(ObjClass::TsDictionary, dict.oid), "regdictionary")
            }
            _ => return self.run_ext(stmt),
        };
        let identity = |env: &CatalogEnv| match addr.class {
            ObjClass::TsConfig => env.ts_config_by_oid(addr.oid).map(|c| (c.namespace, c.name)),
            _ => env.ts_dict_by_oid(addr.oid).map(|d| (d.namespace, d.name)),
        };
        let old = identity(&before);
        self.run_ext(stmt)?;
        let new = identity(&self.env()?);
        let (Some((old_ns, old_name)), Some((new_ns, new_name))) = (old, new) else { return Ok(()) };
        if old_ns == new_ns && old_name == new_name {
            return Ok(());
        }
        let change = NameChange::RegObject {
            regtype,
            old_schema: self.schema_name(old_ns)?,
            old: old_name.clone(),
            new_schema: self.schema_name(new_ns)?,
            new: new_name,
        };
        self.rewrite_dependents(&[addr], &change, rewriter)?;
        self.rewrite_statement_texts(&before, &old_name, rewriter)
    }

    pub fn alter_ts_config(&mut self, name: &QName, action: &AlterExt) -> Result<()> {
        let env = self.env()?;
        let config = env
            .lookup_ts_config(name)?
            .ok_or_else(|| missing("configuration", name))?;
        let addr = address(config.oid);
        self.require_owner(&addr)?;
        if addr.is_pinned() {
            return Err(PgError::unimplemented(
                "CAT-EXT-TS",
                "altering builtin text search configurations",
            ));
        }
        self.alter_ext_generic(&addr, action)
    }

    pub fn create_ts_dict(&mut self, name: &QName, defs: &[(String, Option<TsArg>)]) -> Result<()> {
        let env = self.env()?;
        let ns = match &name.schema {
            Some(schema) => env.explicit_namespace_oid(schema)?,
            None => env.creation_namespace()?,
        };
        self.require_schema_create(ns)?;
        let mut template = None;
        let mut rest = Vec::new();
        for (option, value) in defs {
            if option != "template" {
                rest.push((option.clone(), value.clone()));
                continue;
            }
            let value = match value {
                Some(TsArg::Name(n)) => n.clone(),
                Some(TsArg::Text(s)) => QName::new(None, s.clone()),
                Some(TsArg::Number(n)) => QName::new(None, n.clone()),
                None => return Err(PgError::new(SqlState::SYNTAX_ERROR, "template requires a parameter")),
            };
            template = Some(env.resolve_ts_template(&value)?);
        }
        let template = template.ok_or_else(|| {
            PgError::new(SqlState::INVALID_OBJECT_DEFINITION, "text search template is required")
        })?;
        let options = options_of(&rest);
        env.build_ts_dictionary(template, &options)?;
        let options = serialize(&options)?;
        if env.ts_dict_in_namespace(ns, &name.name).is_some() {
            return Err(errors::catalog_key_exists(
                "pg_ts_dict",
                "pg_ts_dict_dictname_index",
                format!("Key (dictname, dictnamespace)=({}, {ns}) already exists.", name.name),
            ));
        }
        let oid = self.new_oid()?;
        self.put_ext(ExtObject::TsDict(TsDict {
            oid,
            name: name.name.clone(),
            namespace: ns,
            owner: self.current_user(),
            template,
            options,
        }))?;
        self.record_created(ObjectAddress::new(ObjClass::TsDictionary, oid));
        Ok(())
    }

    /// The dictionary an ALTER names, which the current user must own.
    fn owned_ts_dict(&mut self, name: &QName) -> Result<TsDict> {
        let dict = self.env()?.resolve_ts_dict(name)?;
        let addr = ObjectAddress::new(ObjClass::TsDictionary, dict.oid);
        self.require_owner(&addr)?;
        if addr.is_pinned() {
            return Err(PgError::unimplemented("CAT-EXT-TS", "altering builtin text search dictionaries"));
        }
        Ok(dict)
    }

    pub fn alter_ts_dict_options(&mut self, name: &QName, defs: &[(String, Option<TsArg>)]) -> Result<()> {
        let mut dict = self.owned_ts_dict(name)?;
        let mut options = match &dict.options {
            Some(text) => tslex::deserialize_options(text)?,
            None => Vec::new(),
        };
        for option in options_of(defs) {
            options.retain(|old| old.name != option.name);
            if option.value.is_some() {
                options.push(option);
            }
        }
        self.env()?.build_ts_dictionary(dict.template, &options)?;
        dict.options = serialize(&options)?;
        self.put_ext(ExtObject::TsDict(dict))
    }

    pub fn alter_ts_dict(&mut self, name: &QName, action: &AlterExt) -> Result<()> {
        let dict = self.owned_ts_dict(name)?;
        self.alter_ext_generic(&ObjectAddress::new(ObjClass::TsDictionary, dict.oid), action)
    }

    /// `DROP TEXT SEARCH PARSER | TEMPLATE`. Both belong to the superusers.
    pub fn drop_ts_parsers(&mut self, template: bool, names: &[QName], if_exists: bool, cascade: bool) -> Result<()> {
        let kind = if template { "template" } else { "parser" };
        let class = if template { ObjClass::TsTemplate } else { ObjClass::TsParser };
        let env = self.env()?;
        let user = self.current_user();
        let mut targets = Vec::new();
        for name in names {
            if let Some(schema) = &name.schema
                && if_exists && env.explicit_namespace(schema).is_none() {
                    self.notice(crate::errors::schema_does_not_exist_skipping(schema));
                    continue;
                }
            let found = if template {
                env.lookup_ts_template(name)?.map(|t| t.oid)
            } else {
                env.lookup_ts_parser(name)?.map(|p| p.oid)
            };
            let Some(oid) = found else {
                if !if_exists {
                    return Err(missing(kind, name));
                }
                let message = format!("text search {kind} \"{}\" does not exist, skipping", name.display());
                self.notice(PgError::notice(message));
                continue;
            };
            if !self.is_superuser(user)? {
                return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "must be superuser"));
            }
            if oid < pgarbor_common::FIRST_NORMAL_OID {
                return Err(PgError::new(
                    SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                    format!("cannot drop text search {kind} {} because it is required by the database system", name.name),
                ));
            }
            targets.push(ObjectAddress::new(class, oid));
        }
        self.drop_objects(&targets, if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }

    /// The function a definition element of a parser or template names, which must take `args` and
    /// return `result`.
    fn ts_support_function(&mut self, value: Option<&TsArg>, option: &str, args: &[Oid], result: Oid) -> Result<Oid> {
        let name = match value {
            Some(TsArg::Name(n)) => n.clone(),
            Some(TsArg::Text(s)) => QName::new(None, s.clone()),
            Some(TsArg::Number(n)) => QName::new(None, n.clone()),
            None => return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("{option} requires a parameter"))),
        };
        let env = self.env()?;
        let oid = lookup_func_exact(&env, &name, args, false)?
            .ok_or_else(|| PgError::internal("support function lookup"))?;
        let candidates = env.function_candidates(name.schema.as_deref(), &name.name)?;
        if !candidates.iter().any(|c| c.oid == oid && c.ret == result) {
            return Err(PgError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                format!(
                    "function {} should return type {}",
                    func_signature(&env, &name, args),
                    pgarbor_types::names::display_name(&env, result)
                ),
            ));
        }
        Ok(oid)
    }

    pub fn create_ts_support(&mut self, template: bool, name: &QName, defs: &[(String, Option<TsArg>)]) -> Result<()> {
        const INTERNAL: Oid = 2281;
        const INT4: Oid = 23;
        const VOID: Oid = 2278;
        const TSQUERY: Oid = 3615;
        let kind = if template { "template" } else { "parser" };
        let user = self.current_user();
        if !self.is_superuser(user)? {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("must be superuser to create text search {kind}s"),
            ));
        }
        let env = self.env()?;
        let ns = match &name.schema {
            Some(schema) => env.explicit_namespace_oid(schema)?,
            None => env.creation_namespace()?,
        };
        // Parameter name, argument types and result type, in the order PG requires them.
        let params: &[(&str, &[Oid], Oid)] = if template {
            &[("init", &[INTERNAL], INTERNAL), ("lexize", &[INTERNAL; 4], INTERNAL)]
        } else {
            &[
                ("start", &[INTERNAL, INT4], INTERNAL),
                ("gettoken", &[INTERNAL; 3], INTERNAL),
                ("end", &[INTERNAL], VOID),
                ("headline", &[INTERNAL, INTERNAL, TSQUERY], INTERNAL),
                ("lextypes", &[INTERNAL], INTERNAL),
            ]
        };
        let mut functions = vec![0; params.len()];
        for (option, value) in defs {
            let Some(at) = params.iter().position(|p| p.0 == option) else {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("text search {kind} parameter \"{option}\" not recognized"),
                ));
            };
            let (_, args, result) = params[at];
            functions[at] = self.ts_support_function(value.as_ref(), option, args, result)?;
        }
        for (param, function) in params.iter().zip(&functions) {
            if *function == 0 && !matches!(param.0, "init" | "headline") {
                return Err(PgError::new(
                    SqlState::INVALID_OBJECT_DEFINITION,
                    format!("text search {kind} {} method is required", param.0),
                ));
            }
        }
        let taken = if template {
            env.ts_template_in_namespace(ns, &name.name).is_some()
        } else {
            env.ts_parser_in_namespace(ns, &name.name).is_some()
        };
        if taken {
            let (index, table, column) = if template {
                ("pg_ts_template_tmplname_index", "pg_ts_template", "tmpl")
            } else {
                ("pg_ts_parser_prsname_index", "pg_ts_parser", "prs")
            };
            let detail = format!("Key ({column}name, {column}namespace)=({}, {ns}) already exists.", name.name);
            return Err(errors::catalog_key_exists(table, index, detail));
        }
        // Only the functions of the built-in parser and dictionaries can be run.
        let oid = match functions[..] {
            [init, lexize] => {
                let known = env.ts_lexize_template(lexize);
                if !known.is_some_and(|(_, its)| init == 0 || init == its) {
                    return Err(PgError::unimplemented("CAT-EXT-TS", "text search templates with other functions"));
                }
                let oid = self.new_oid()?;
                let name = name.name.clone();
                self.put_ext(ExtObject::TsTemplate(TsTemplate { oid, name, namespace: ns, init, lexize }))?;
                oid
            }
            [start, token, end, headline, lextype] => {
                let (_, _, [s, t, e, h, l]) = DEFAULT_PARSER_ROW;
                if (start, token, end, lextype) != (s, t, e, l) || !(headline == 0 || headline == h) {
                    return Err(PgError::unimplemented("CAT-EXT-TS", "text search parsers with other functions"));
                }
                let oid = self.new_oid()?;
                let name = name.name.clone();
                let parser = TsParser { oid, name, namespace: ns, start, token, end, lextype, headline };
                self.put_ext(ExtObject::TsParser(parser))?;
                oid
            }
            _ => return Err(PgError::internal("text search function list")),
        };
        let class = if template { ObjClass::TsTemplate } else { ObjClass::TsParser };
        self.record_created(ObjectAddress::new(class, oid));
        Ok(())
    }

    pub fn alter_ts_support(&mut self, template: bool, name: &QName, action: &AlterExt) -> Result<()> {
        let env = self.env()?;
        let (kind, class, found) = if template {
            ("template", ObjClass::TsTemplate, env.lookup_ts_template(name)?.map(|t| t.oid))
        } else {
            ("parser", ObjClass::TsParser, env.lookup_ts_parser(name)?.map(|p| p.oid))
        };
        let addr = ObjectAddress::new(class, found.ok_or_else(|| missing(kind, name))?);
        if addr.is_pinned() {
            return Err(PgError::unimplemented("CAT-EXT-TS", "altering builtin text search parsers and templates"));
        }
        self.alter_ext_generic(&addr, action)
    }

    pub fn drop_ts_dicts(&mut self, names: &[QName], if_exists: bool, cascade: bool) -> Result<()> {
        let env = self.env()?;
        let mut targets = Vec::new();
        for name in names {
            let dict = match env.lookup_ts_dict(name) {
                Ok(dict) => dict,
                Err(error) if if_exists && error.sqlstate == SqlState::INVALID_SCHEMA_NAME => { self.notice(PgError::notice(format!("{}, skipping", error.message))); continue; }
                Err(error) => return Err(error),
            };
            match dict {
                Some(dict) => {
                    let addr = ObjectAddress::new(ObjClass::TsDictionary, dict.oid);
                    self.require_drop(&addr, Written::as_named(&name.display()))?;
                    targets.push(addr);
                }
                None if if_exists => { self.notice(PgError::notice(format!("{}, skipping", missing("dictionary", name).message))); }
                None => return Err(missing("dictionary", name)),
            }
        }
        self.drop_objects(&targets, if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }

    pub fn drop_ts_configs(&mut self, names: &[QName], if_exists: bool, cascade: bool) -> Result<()> {
        let env = self.env()?;
        let mut targets = Vec::new();
        for name in names {
            let config = match env.lookup_ts_config(name) {
                Ok(config) => config,
                Err(error) if if_exists && error.sqlstate == SqlState::INVALID_SCHEMA_NAME => { self.notice(PgError::notice(format!("{}, skipping", error.message))); continue; }
                Err(error) => return Err(error),
            };
            if let Some(config) = config {
                let addr = address(config.oid);
                self.require_drop(&addr, Written::as_named(&name.display()))?;
                targets.push(addr);
            } else if if_exists { self.notice(PgError::notice(format!("{}, skipping", missing("configuration", name).message))); } else { return Err(missing("configuration", name)); }
        }
        self.drop_objects(&targets, if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ts_qualified_name_and_drop_pinned_config() -> Result<()> {
        let (mut kv, env) = crate::testing::bootstrapped()?;
        assert_eq!(env.qualified_name("postgres.pg_catalog.english")?, QName::new(Some("pg_catalog".into()), "english"));
        let e1 = env.qualified_name("otherdb.pg_catalog.english").unwrap_err();
        assert_eq!((e1.sqlstate, e1.message.as_str()), (SqlState::FEATURE_NOT_SUPPORTED, "cross-database references are not implemented: otherdb.pg_catalog.english"));
        let e_many = env.qualified_name("a.b.c.d").unwrap_err();
        assert_eq!((e_many.sqlstate, e_many.message.as_str()), (SqlState::SYNTAX_ERROR, "improper qualified name (too many dotted names): a.b.c.d"));
        crate::testing::run(&mut kv, &env, |t| {
            let e2 = t.drop_ts_configs(&[QName::new(Some("pg_catalog".into()), "english")], false, false).unwrap_err();
            assert_eq!((e2.sqlstate, e2.message.as_str()), (SqlState::DEPENDENT_OBJECTS_STILL_EXIST, "cannot drop text search configuration english because it is required by the database system"));
            Ok(())
        })?;
        // When a user schema shadows `english`, dropping `pg_catalog.english` must qualify the name.
        let path = crate::search_path::SearchPath::parse("public, pg_catalog")?;
        let shadowed = CatalogEnv::new(env.snapshot().clone(), &path, env.current_user())?;
        let (_, shadowed) = crate::testing::run(&mut kv, &shadowed, |t| {
            t.create_ts_config(&QName::new(Some("public".into()), "english"), &[("copy".into(), TsOptionValue::Name(QName::new(Some("pg_catalog".into()), "english")))])
        })?;
        crate::testing::run(&mut kv, &shadowed, |t| {
            let e3 = t.drop_ts_configs(&[QName::new(Some("pg_catalog".into()), "english")], false, false).unwrap_err();
            assert_eq!((e3.sqlstate, e3.message.as_str()), (SqlState::DEPENDENT_OBJECTS_STILL_EXIST, "cannot drop text search configuration pg_catalog.english because it is required by the database system"));
            Ok(())
        }).map(|_| ())
    }
}
