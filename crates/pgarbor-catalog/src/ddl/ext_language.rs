//! CREATE/ALTER/DROP LANGUAGE and CREATE/DROP TRANSFORM (amendment pgarbor-catalog-languages).
//!
//! PG sources: `commands/proclang.c` (`CreateProceduralLanguage`, `get_language_oid`),
//! `commands/alter.c` (generic RENAME / OWNER), `commands/functioncmds.c` (`CreateTransform`,
//! `check_transform_function`, `get_transform_oid`), `commands/dropcmds.c`.
//!
//! The builtin languages are compiled in. RENAME, OWNER, GRANT and CREATE OR REPLACE store a full
//! `pg_language` row under the builtin OID, which then replaces the compiled-in one
//! (`CatalogSnapshot::languages`).
use crate::acl::{self, aclnewowner, AclObject, RoleGraph};
use crate::ddl::ext_operator::{func_rettype, lookup_func_exact, lookup_func_ref, resolve_tn};
use crate::ddl::ext_spec::{AlterExt, FuncRef, QName};
use crate::ddl::schema::check_can_set_role;
use crate::env::CatalogEnv;
use crate::errors;
use crate::ext::language_does_not_exist;
use crate::model::*;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::ProcKind;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::names::{display_name, TypeName};
use pgarbor_types::oids;

fn language_addr(oid: Oid) -> ObjectAddress {
    ObjectAddress::new(ObjClass::Language, oid)
}

/// 42710 `language "x" already exists`.
fn language_exists(name: &str) -> PgError {
    PgError::new(SqlState::DUPLICATE_OBJECT, format!("language \"{name}\" already exists"))
}

/// What CREATE TRANSFORM checks of a function (`check_transform_function` and the result type).
struct TransformFunction {
    volatile: bool,
    kind: ProcKind,
    retset: bool,
    args: Vec<Oid>,
    ret: Oid,
}

impl TransformFunction {
    fn load(env: &CatalogEnv, oid: Oid) -> Result<TransformFunction> {
        if let Some(p) = pgarbor_types::catalog_data::builtin_proc(oid) {
            return Ok(TransformFunction {
                volatile: p.volatility == pgarbor_types::catalog_data::Volatility::Volatile,
                kind: p.kind,
                retset: p.retset,
                args: p.arg_types.to_vec(),
                ret: p.ret,
            });
        }
        let f = env.snapshot().function(oid).ok_or_else(|| errors::cache_lookup_failed("function", oid))?;
        Ok(TransformFunction {
            volatile: f.volatility == FuncVolatility::Volatile,
            kind: f.kind.to_types(),
            retset: f.retset,
            args: f.in_arg_types(),
            ret: f.ret,
        })
    }

    fn check(&self) -> Result<()> {
        let invalid = |m: &str| Err(PgError::new(SqlState::INVALID_OBJECT_DEFINITION, m));
        if self.volatile {
            return invalid("transform function must not be volatile");
        }
        if self.kind != ProcKind::Function {
            return invalid("transform function must be a normal function");
        }
        if self.retset {
            return invalid("transform function must not return a set");
        }
        if self.args.len() != 1 {
            return invalid("transform function must take one argument");
        }
        if self.args[0] != oids::INTERNAL {
            return invalid("first argument of transform function must be type internal");
        }
        Ok(())
    }
}

/// 42501 `permission denied for language x` when `role` may not write code in the language: a trusted one
/// needs USAGE, an untrusted one superuser (PG `CreateFunction`, `ExecuteDoStmt`).
pub fn require_code_in_language(graph: &RoleGraph, role: Oid, lang: &Language) -> Result<()> {
    if lang.trusted {
        require_usage(graph, role, lang)
    } else if graph.is_superuser(role) {
        Ok(())
    } else {
        Err(errors::permission_denied_for("language", &lang.name))
    }
}

fn require_usage(graph: &RoleGraph, role: Oid, lang: &Language) -> Result<()> {
    let eff = acl::effective_acl(AclObject::Language, lang.owner, lang.acl.as_ref())?;
    if acl::has_privilege(graph, role, lang.owner, &eff, acl_mode::USAGE)? {
        Ok(())
    } else {
        Err(errors::permission_denied_for("language", &lang.name))
    }
}

impl<'a> CatalogTxn<'a> {
    /// CREATE [OR REPLACE] [TRUSTED] LANGUAGE name HANDLER h [INLINE i] [VALIDATOR v].
    pub fn create_language(
        &mut self,
        or_replace: bool,
        trusted: bool,
        name: &str,
        handler: &QName,
        inline: Option<&QName>,
        validator: Option<&QName>,
    ) -> Result<Oid> {
        if !self.current_is_superuser_ext()? {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                "must be superuser to create custom procedural language",
            ));
        }
        let env = self.env()?;
        let call_handler = lookup_func_exact(&env, handler, &[], false)?.unwrap_or(0);
        if func_rettype(&env, call_handler) != oids::LANGUAGE_HANDLER {
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("function {} must return type language_handler", handler.display()),
            ));
        }
        let inline_handler = match inline {
            Some(f) => lookup_func_exact(&env, f, &[oids::INTERNAL], false)?.unwrap_or(0),
            None => 0,
        };
        let validator = match validator {
            Some(f) => lookup_func_exact(&env, f, &[oids::OID], false)?.unwrap_or(0),
            None => 0,
        };
        let existing = env.snapshot().language_by_name(name);
        let is_new = existing.is_none();
        let row = match existing {
            Some(_) if !or_replace => return Err(language_exists(name)),
            // The owner and the privileges stay as they are.
            Some(old) => Language { is_pl: true, trusted, call_handler, inline_handler, validator, ..old },
            None => Language {
                oid: self.new_oid()?,
                name: name.to_string(),
                owner: self.current_user(),
                is_pl: true,
                trusted,
                call_handler,
                inline_handler,
                validator,
                acl: None,
            },
        };
        let oid = row.oid;
        self.put_ext(ExtObject::Language(row))?;
        if is_new {
            self.record_created(language_addr(oid));
        }
        Ok(oid)
    }

    /// ALTER LANGUAGE name RENAME TO / OWNER TO.
    pub fn alter_language(&mut self, name: &str, action: &AlterExt) -> Result<()> {
        let mut lang = self.snapshot()?.language_by_name(name).ok_or_else(|| language_does_not_exist(name))?;
        match action {
            AlterExt::Rename(new_name) => {
                self.require_owner(&language_addr(lang.oid))?;
                if self.snapshot()?.language_by_name(new_name).is_some() {
                    return Err(language_exists(new_name));
                }
                lang.name = new_name.clone();
            }
            AlterExt::Owner(new_owner) => {
                if lang.owner == *new_owner {
                    return Ok(());
                }
                self.require_owner(&language_addr(lang.oid))?;
                let cur = self.current_user();
                if !self.is_superuser(cur)? {
                    let snap = self.snapshot()?;
                    let graph = RoleGraph::build(&snap, self.env()?.database())?;
                    check_can_set_role(&snap, &graph, cur, *new_owner)?;
                }
                self.set_language_owner(&mut lang, *new_owner)?;
            }
            AlterExt::SetSchema(_) => return Err(PgError::internal("ALTER LANGUAGE has no SET SCHEMA")),
        }
        self.put_ext(ExtObject::Language(lang))
    }

    /// The owner change itself: ACL entries of the old owner move to the new one.
    pub(crate) fn set_language_owner(&mut self, lang: &mut Language, new_owner: Oid) -> Result<()> {
        if let Some(a) = &lang.acl {
            lang.acl = Some(aclnewowner(a, lang.owner, new_owner)?);
        }
        lang.owner = new_owner;
        Ok(())
    }

    /// DROP LANGUAGE.
    pub fn drop_languages(&mut self, if_exists: bool, names: &[String], cascade: bool) -> Result<()> {
        let mut targets = Vec::new();
        for n in names {
            match self.snapshot()?.language_by_name(n) {
                Some(l) => {
                    let addr = language_addr(l.oid);
                    self.require_owner(&addr)?;
                    targets.push(addr);
                }
                None if if_exists => {
                    self.notice(PgError::notice(format!("language \"{n}\" does not exist, skipping")));
                }
                None => return Err(language_does_not_exist(n)),
            }
        }
        if targets.is_empty() {
            return Ok(());
        }
        self.drop_objects(&targets, if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }

    /// 42501 `permission denied for language x` without USAGE for `role`.
    pub fn require_language_usage(&mut self, role: Oid, lang: &Language) -> Result<()> {
        let snap = self.snapshot()?;
        require_usage(&RoleGraph::build(&snap, self.env()?.database())?, role, lang)
    }

    // ---------------------------------------------------------------- transforms

    /// CREATE [OR REPLACE] TRANSFORM.
    pub fn create_transform(
        &mut self,
        or_replace: bool,
        ty: &TypeName,
        language: &str,
        from_sql: Option<&FuncRef>,
        to_sql: Option<&FuncRef>,
    ) -> Result<Oid> {
        let env = self.env()?;
        let type_oid = resolve_tn(&env, ty)?;
        match env.type_info(type_oid).map(|i| i.typtype) {
            Some(b'p') => {
                return Err(PgError::new(
                    SqlState::WRONG_OBJECT_TYPE,
                    format!("data type {} is a pseudo-type", ty.grammar_text()),
                ))
            }
            Some(b'd') => {
                return Err(PgError::new(
                    SqlState::WRONG_OBJECT_TYPE,
                    format!("data type {} is a domain", ty.grammar_text()),
                ))
            }
            _ => {}
        }
        self.require_owner(&ObjectAddress::type_(type_oid))?;
        self.require_type_usage(type_oid)?;
        let lang = env.snapshot().language_by_name(language).ok_or_else(|| language_does_not_exist(language))?;
        let cur = self.current_user();
        self.require_language_usage(cur, &lang)?;

        let from_oid = match from_sql {
            Some(f) => {
                let oid = self.transform_function(&env, f)?;
                let info = TransformFunction::load(&env, oid)?;
                if info.ret != oids::INTERNAL {
                    return Err(PgError::new(
                        SqlState::INVALID_OBJECT_DEFINITION,
                        "return data type of FROM SQL function must be internal",
                    ));
                }
                info.check()?;
                oid
            }
            None => 0,
        };
        let to_oid = match to_sql {
            Some(f) => {
                let oid = self.transform_function(&env, f)?;
                let info = TransformFunction::load(&env, oid)?;
                if info.ret != type_oid {
                    return Err(PgError::new(
                        SqlState::INVALID_OBJECT_DEFINITION,
                        "return data type of TO SQL function must be the transform data type",
                    ));
                }
                info.check()?;
                oid
            }
            None => 0,
        };

        let existing = env.snapshot().transform_for(type_oid, lang.oid).map(|t| t.oid);
        let oid = match existing {
            Some(_) if !or_replace => {
                return Err(PgError::new(
                    SqlState::DUPLICATE_OBJECT,
                    format!(
                        "transform for type {} language \"{language}\" already exists",
                        display_name(&env, type_oid)
                    ),
                ))
            }
            Some(oid) => oid,
            None => self.new_oid()?,
        };
        self.put_ext(ExtObject::Transform(Transform {
            oid,
            type_oid,
            language: lang.oid,
            from_sql: from_oid,
            to_sql: to_oid,
        }))?;
        if existing.is_none() {
            self.record_created(ObjectAddress::new(ObjClass::Transform, oid));
        }
        Ok(oid)
    }

    /// Look up a transform function; the current user must own it and may execute it.
    fn transform_function(&mut self, env: &CatalogEnv, f: &FuncRef) -> Result<Oid> {
        let oid = lookup_func_ref(env, f)?;
        self.require_owner(&ObjectAddress::proc(oid))?;
        self.require_function_execute(oid)?;
        Ok(oid)
    }

    /// DROP TRANSFORM.
    pub fn drop_transform(&mut self, if_exists: bool, ty: &TypeName, language: &str, cascade: bool) -> Result<()> {
        let env = self.env()?;
        let type_oid = match resolve_tn(&env, ty) {
            Ok(o) => o,
            Err(e) if if_exists && e.sqlstate == SqlState::UNDEFINED_OBJECT => {
                self.notice(PgError::notice(format!("type \"{}\" does not exist, skipping", ty.grammar_text())));
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let lang = env.snapshot().language_by_name(language);
        if lang.is_none() && !if_exists {
            return Err(language_does_not_exist(language));
        }
        let Some(t) = lang.and_then(|l| env.snapshot().transform_for(type_oid, l.oid)) else {
            if if_exists {
                self.notice(PgError::notice(format!(
                    "transform for type {} language \"{language}\" does not exist, skipping",
                    ty.grammar_text()
                )));
                return Ok(());
            }
            return Err(transform_does_not_exist(&env, type_oid, language));
        };
        self.require_owner(&ObjectAddress::type_(type_oid))?;
        let addr = ObjectAddress::new(ObjClass::Transform, t.oid);
        self.drop_objects(&[addr], if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }
}

/// 42704 `transform for type t language "l" does not exist`.
pub fn transform_does_not_exist(env: &CatalogEnv, type_oid: Oid, language: &str) -> PgError {
    PgError::new(
        SqlState::UNDEFINED_OBJECT,
        format!("transform for type {} language \"{language}\" does not exist", display_name(env, type_oid)),
    )
}
