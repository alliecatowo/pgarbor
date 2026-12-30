//! Role, group, ownership, default-privilege, parameter-grant, and DROP DATABASE parsers.
use super::obj::stored_setting;
use super::{
    conflicting, dotted_name, is_eof, is_word, parse_drop_behavior, role_spec, unsupported, Cx,
    Parsed,
};
use crate::diag;
use crate::extra_stmt::{
    AlterDefaultPrivileges, DefaultAclObject, ExtraStatement, GrantedRole, ParameterGrant,
    RoleOptionAst, RoleOptionItem, RoleStmtKind,
};
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::Ident;
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, TokenWithSpan};

/// PG `DropOwnedStmt`: `DROP OWNED BY role_list opt_drop_behavior`.
/// PG `AlterDefaultPrivilegesStmt` (gram.y): `ALTER DEFAULT PRIVILEGES [DefACLOption ...] DefACLAction`.
/// `DefACLOption` is `FOR {ROLE|USER} role_list` or `IN SCHEMA name_list` (each at most once). `DefACLAction`
/// is `GRANT privileges ON target TO grantees [WITH GRANT OPTION]` or `REVOKE [GRANT OPTION FOR]
/// privileges ON target FROM grantees [CASCADE|RESTRICT]`; `privileges` is `ALL [PRIVILEGES]` or a
/// name list with optional column lists; `target` is `TABLES | FUNCTIONS | ROUTINES | SEQUENCES |
/// TYPES | SCHEMAS | LARGE OBJECTS`. Singular `TABLE` and any other word are syntax errors.
pub(super) fn parse_alter_default_privileges(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("DEFAULT")?;
    cx.expect_word("PRIVILEGES")?;
    let mut for_roles = Vec::new();
    let mut schemas = Vec::new();
    loop {
        if cx.word("FOR") {
            if !(cx.word("ROLE") || cx.word("USER")) {
                return Err(cx.fail_here());
            }
            if !for_roles.is_empty() {
                return Err(conflicting(cx, &cx.peek()));
            }
            for_roles.extend(cx.comma_list(role_spec)?);
        } else if cx.word("IN") {
            cx.expect_word("SCHEMA")?;
            if !schemas.is_empty() {
                return Err(conflicting(cx, &cx.peek()));
            }
            schemas.extend(cx.comma_list(|c| c.ident())?);
        } else {
            break;
        }
    }
    let (is_grant, grant_option_for) = if cx.word("GRANT") {
        (true, false)
    } else if cx.word("REVOKE") {
        let option_for = cx.word("GRANT");
        if option_for {
            cx.expect_word("OPTION")?;
            cx.expect_word("FOR")?;
        }
        (false, option_for)
    } else {
        return Err(cx.fail_here());
    };
    let (privileges, has_column_list) = privilege_list(cx)?;
    cx.expect_word("ON")?;
    let object = if cx.word("TABLES") {
        DefaultAclObject::Tables
    } else if cx.word("FUNCTIONS") || cx.word("ROUTINES") {
        DefaultAclObject::Functions
    } else if cx.word("SEQUENCES") {
        DefaultAclObject::Sequences
    } else if cx.word("TYPES") {
        DefaultAclObject::Types
    } else if cx.word("SCHEMAS") {
        DefaultAclObject::Schemas
    } else if cx.word("LARGE") {
        cx.expect_word("OBJECTS")?;
        DefaultAclObject::LargeObjects
    } else {
        return Err(cx.fail_here());
    };
    let grantees;
    let mut with_grant_option = false;
    let mut cascade = false;
    if is_grant {
        cx.expect_word("TO")?;
        grantees = cx.comma_list(|cx| { cx.word("GROUP"); role_spec(cx) })?;
        if cx.word("WITH") {
            cx.expect_word("GRANT")?;
            cx.expect_word("OPTION")?;
            with_grant_option = true;
        }
    } else {
        cx.expect_word("FROM")?;
        grantees = cx.comma_list(|cx| { cx.word("GROUP"); role_spec(cx) })?;
        cascade = parse_drop_behavior(cx);
    }
    cx.finish()?;
    Ok(ExtraStatement::AlterDefaultPrivileges(AlterDefaultPrivileges {
        for_roles,
        schemas,
        is_grant,
        grant_option_for,
        privileges,
        has_column_list,
        object,
        grantees,
        with_grant_option,
        cascade,
    }))
}

/// gram.y `privileges`: `ALL [PRIVILEGES]` (`None`) or privilege names, and whether one has a column list.
/// `ALTER SYSTEM` is one name of two words.
fn privilege_list(cx: &mut Cx<'_>) -> Result<(Option<Vec<Ident>>, bool)> {
    let mut has_column_list = false;
    if cx.word("ALL") {
        cx.word("PRIVILEGES");
        if cx.token(&Token::LParen) {
            has_column_list = true;
            cx.comma_list(|c| c.ident())?;
            cx.expect_token(&Token::RParen)?;
        }
        return Ok((None, has_column_list));
    }
    let names = cx.comma_list(|c| {
        let start = c.peek().span;
        if c.word("ALTER") {
            c.expect_word("SYSTEM")?;
            return Ok(Ident::with_span(start, "ALTER SYSTEM"));
        }
        let name = c.ident()?;
        if c.token(&Token::LParen) {
            has_column_list = true;
            c.comma_list(|c| c.ident())?;
            c.expect_token(&Token::RParen)?;
        }
        Ok(name)
    })?;
    Ok((Some(names), has_column_list))
}

/// Is the chunk a `GRANT` or `REVOKE` of privileges `ON PARAMETER name`? A table named `parameter`
/// (`ON parameter TO role`) is not: no name follows the word there.
pub(super) fn is_parameter_grant(tokens: &[TokenWithSpan]) -> bool {
    let sig: Vec<&TokenWithSpan> = tokens.iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).collect();
    let Some(first) = sig.first() else { return false };
    if !is_word(first, "GRANT") && !is_word(first, "REVOKE") {
        return false;
    }
    let Some(on) = sig.iter().position(|t| is_word(t, "ON")) else { return false };
    sig.get(on + 1).is_some_and(|t| is_word(t, "PARAMETER"))
        && sig.get(on + 2).is_some_and(|t| {
            matches!(t.token, Token::Word(_)) && !is_word(t, "TO") && !is_word(t, "FROM")
        })
}

/// `GRANT privileges ON PARAMETER name, ... TO role, ... [WITH GRANT OPTION] [GRANTED BY role]` and
/// `REVOKE [GRANT OPTION FOR] privileges ON PARAMETER name, ... FROM role, ... [GRANTED BY role]
/// [CASCADE | RESTRICT]`.
pub(super) fn parse_parameter_grant(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    let is_grant = cx.word("GRANT");
    let mut grant_option = false;
    if !is_grant {
        cx.expect_word("REVOKE")?;
        if cx.word("GRANT") {
            cx.expect_word("OPTION")?;
            cx.expect_word("FOR")?;
            grant_option = true;
        }
    }
    let (privileges, has_column_list) = privilege_list(cx)?;
    cx.expect_word("ON")?;
    cx.expect_word("PARAMETER")?;
    let parameters = cx.comma_list(dotted_name)?;
    cx.expect_word(if is_grant { "TO" } else { "FROM" })?;
    let grantees = role_list(cx)?;
    if is_grant && cx.word("WITH") {
        cx.expect_word("GRANT")?;
        cx.expect_word("OPTION")?;
        grant_option = true;
    }
    let granted_by = parse_granted_by(cx)?;
    let cascade = !is_grant && parse_drop_behavior(cx);
    cx.finish()?;
    Ok(ExtraStatement::ParameterGrant(ParameterGrant {
        is_grant,
        grant_option,
        privileges,
        has_column_list,
        parameters,
        grantees,
        granted_by,
        cascade,
    }))
}

pub(super) fn parse_drop_owned(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("DROP")?;
    cx.expect_word("OWNED")?;
    cx.expect_word("BY")?;
    let roles = cx.comma_list(role_spec)?;
    let cascade = parse_drop_behavior(cx);
    cx.finish()?;
    Ok(ExtraStatement::DropOwned { roles, cascade })
}

/// PG `DropdbStmt`: `DROP DATABASE [IF EXISTS] name [[WITH] (FORCE [, ...])]`.
pub(super) fn parse_drop_database(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("DROP")?;
    cx.expect_word("DATABASE")?;
    let if_exists = cx.word("IF");
    if if_exists {
        cx.expect_word("EXISTS")?;
    }
    let name = cx.ident()?;
    let with = cx.word("WITH");
    let mut force = false;
    if cx.token(&Token::LParen) {
        cx.comma_list(|cx| cx.expect_word("FORCE"))?;
        cx.expect_token(&Token::RParen)?;
        force = true;
    } else if with {
        return Err(cx.fail_here());
    }
    cx.finish()?;
    Ok(ExtraStatement::DropDatabase { name, if_exists, force })
}

/// PG `ReassignOwnedStmt`: `REASSIGN OWNED BY role_list TO RoleSpec`.
pub(super) fn parse_reassign_owned(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("REASSIGN")?;
    cx.expect_word("OWNED")?;
    cx.expect_word("BY")?;
    let old_roles = cx.comma_list(role_spec)?;
    cx.expect_word("TO")?;
    let new_role = role_spec(cx)?;
    cx.finish()?;
    Ok(ExtraStatement::ReassignOwned { old_roles, new_role })
}

/// PG `CreateRoleStmt` / `CreateUserStmt` / `CreateGroupStmt`:
/// `CREATE {ROLE|USER|GROUP} RoleId opt_with OptRoleList`.
pub(super) fn parse_create_role(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("CREATE")?;
    let kind = if cx.word("ROLE") {
        RoleStmtKind::Role
    } else if cx.word("USER") {
        RoleStmtKind::User
    } else {
        cx.expect_word("GROUP")?;
        RoleStmtKind::Group
    };
    let name = cx.ident()?;
    cx.word("WITH");
    let options = role_options(cx, true)?;
    cx.finish()?;
    Ok(ExtraStatement::CreateRole { kind, name, options })
}

/// PG `AlterRoleStmt`: `ALTER {ROLE|USER} RoleSpec opt_with AlterOptRoleList`, and `AlterRoleSetStmt`:
/// `ALTER {ROLE|USER} {RoleSpec | ALL} [IN DATABASE name] SetResetClause`.
pub(super) fn parse_alter_role(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    if cx.word("GROUP") {
        return parse_alter_group(cx);
    }
    if !cx.word("ROLE") {
        cx.expect_word("USER")?;
    }
    let all = is_word(&cx.peek(), "ALL");
    let name = if all { cx.ident()? } else { role_spec(cx)? };
    if ["IN", "SET", "RESET"].iter().any(|w| is_word(&cx.peek(), w)) {
        let database = if cx.word("IN") {
            cx.expect_word("DATABASE")?;
            Some(cx.ident()?)
        } else {
            None
        };
        let change = match stored_setting(cx)? {
            Parsed::Value(change) => change,
            Parsed::Unsupported(feature) => return Ok(unsupported(feature)),
        };
        cx.finish()?;
        return Ok(ExtraStatement::AlterRoleSetting { name, database, change });
    }
    if all {
        return Err(cx.fail_here());
    }
    cx.word("WITH");
    let options = role_options(cx, false)?;
    cx.finish()?;
    Ok(ExtraStatement::AlterRole { name, options, drop_members: false })
}

/// PG `AlterGroupStmt` and the GROUP form of `RenameStmt`, after `ALTER GROUP`.
fn parse_alter_group(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    let name = role_spec(cx)?;
    if cx.word("RENAME") {
        cx.expect_word("TO")?;
        let new_name = role_spec(cx)?;
        cx.finish()?;
        return Ok(ExtraStatement::RenameGroup { name, new_name });
    }
    let drop_members = !cx.word("ADD");
    if drop_members {
        cx.expect_word("DROP")?;
    }
    cx.expect_word("USER")?;
    let pos = cx.src.pos_of_span(cx.peek().span);
    let members = role_list(cx)?;
    cx.finish()?;
    let options = vec![RoleOptionItem { option: RoleOptionAst::RoleMembers(members), pos }];
    Ok(ExtraStatement::AlterRole { name, options, drop_members })
}

/// PG `SignedIconst` as `i32`: optional sign, then an integer token that fits `int` (a larger one
/// is lexed as a numeric constant, hence a syntax error at the number).
fn signed_iconst(cx: &mut Cx<'_>) -> Result<i32> {
    let neg = if cx.token(&Token::Minus) {
        true
    } else {
        cx.token(&Token::Plus);
        false
    };
    let t = cx.peek();
    match &t.token {
        Token::Number(digits, _) if digits.bytes().all(|b| b.is_ascii_digit()) => match digits.parse::<i32>() {
            Ok(v) => {
                cx.p.next_token();
                Ok(if neg { -v } else { v })
            }
            Err(_) => Err(cx.fail_at(&t)),
        },
        _ => Err(cx.fail_at(&t)),
    }
}

/// `role_list`.
pub(super) fn role_list(cx: &mut Cx<'_>) -> Result<Vec<Ident>> {
    cx.comma_list(role_spec)
}

/// PG `OptRoleList` (`create = true`, `CreateOptRoleElem`) or `AlterOptRoleList` (`AlterOptRoleElem`):
/// options in any order up to the end of the statement.
fn role_options(cx: &mut Cx<'_>, create: bool) -> Result<Vec<RoleOptionItem>> {
    let mut out = Vec::new();
    loop {
        let t = cx.peek();
        if is_eof(&t) {
            break;
        }
        let pos = cx.src.pos_of_span(t.span);
        let option = if cx.word("PASSWORD") {
            if cx.word("NULL") {
                RoleOptionAst::Password(None)
            } else {
                match cx.string_const() {
                    Some(s) => RoleOptionAst::Password(Some(s)),
                    None => return Err(cx.fail_here()),
                }
            }
        } else if cx.word("ENCRYPTED") {
            cx.expect_word("PASSWORD")?;
            match cx.string_const() {
                Some(s) => RoleOptionAst::Password(Some(s)),
                None => return Err(cx.fail_here()),
            }
        } else if cx.word("UNENCRYPTED") {
            cx.expect_word("PASSWORD")?;
            if cx.string_const().is_none() {
                return Err(cx.fail_here());
            }
            let e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "UNENCRYPTED PASSWORD is no longer supported")
                .with_hint("Remove UNENCRYPTED to store the password in encrypted form instead.");
            return Err(diag::with_position(e, pos));
        } else if cx.word("INHERIT") {
            RoleOptionAst::Inherit(true)
        } else if cx.word("CONNECTION") {
            cx.expect_word("LIMIT")?;
            RoleOptionAst::ConnectionLimit(signed_iconst(cx)?)
        } else if cx.word("VALID") {
            cx.expect_word("UNTIL")?;
            match cx.string_const() {
                Some(s) => RoleOptionAst::ValidUntil(s),
                None => return Err(cx.fail_here()),
            }
        } else if cx.word("USER") {
            RoleOptionAst::RoleMembers(role_list(cx)?)
        } else if create && cx.word("SYSID") {
            let n = cx.peek();
            match &n.token {
                Token::Number(d, _) if d.bytes().all(|b| b.is_ascii_digit()) && d.parse::<i32>().is_ok() => {
                    cx.p.next_token();
                    RoleOptionAst::Sysid
                }
                _ => return Err(cx.fail_at(&n)),
            }
        } else if create && cx.word("ADMIN") {
            RoleOptionAst::AdminMembers(role_list(cx)?)
        } else if create && cx.word("ROLE") {
            RoleOptionAst::RoleMembers(role_list(cx)?)
        } else if create && cx.word("IN") {
            if !(cx.word("ROLE") || cx.word("GROUP")) {
                return Err(cx.fail_here());
            }
            RoleOptionAst::AddRoleTo(role_list(cx)?)
        } else if let Token::Word(w) = &t.token {
            // The IDENT production: a plain identifier naming a boolean attribute.
            let word = w.value.to_ascii_lowercase();
            let (which, on) = match word.as_str() {
                "superuser" => (0, true),
                "nosuperuser" => (0, false),
                "createrole" => (1, true),
                "nocreaterole" => (1, false),
                "replication" => (2, true),
                "noreplication" => (2, false),
                "createdb" => (3, true),
                "nocreatedb" => (3, false),
                "login" => (4, true),
                "nologin" => (4, false),
                "bypassrls" => (5, true),
                "nobypassrls" => (5, false),
                "noinherit" => (6, false),
                _ => {
                    // Any identifier that is not a keyword reaches the IDENT action and is reported
                    // there; a keyword in this position is an ordinary syntax error.
                    // SYSID is a PostgreSQL keyword that sqlparser does not list.
                    let pg_keyword = word == "sysid";
                    if w.quote_style.is_some() || (w.keyword == Keyword::NoKeyword && !pg_keyword) {
                        // An unquoted name is folded to lower case by the lexer (PG `downcase_identifier`).
                        let shown = if w.quote_style.is_some() { w.value.clone() } else { w.value.to_ascii_lowercase() };
                        let e = PgError::syntax(format!("unrecognized role option \"{shown}\""), None);
                        return Err(diag::with_position(e, pos));
                    }
                    return Err(cx.fail_at(&t));
                }
            };
            cx.p.next_token();
            match which {
                0 => RoleOptionAst::Superuser(on),
                1 => RoleOptionAst::CreateRole(on),
                2 => RoleOptionAst::Replication(on),
                3 => RoleOptionAst::CreateDb(on),
                4 => RoleOptionAst::Login(on),
                5 => RoleOptionAst::BypassRls(on),
                _ => RoleOptionAst::Inherit(on),
            }
        } else {
            return Err(cx.fail_at(&t));
        };
        out.push(RoleOptionItem { option, pos });
    }
    Ok(out)
}

/// Is the chunk a role-membership `GRANT` / `REVOKE` (no `ON` keyword: `GRANT r TO m`)? Returns whether it
/// is a GRANT (`true`) or a REVOKE (`false`). sqlparser has no AST for the role form, and a privilege
/// grant always has an `ON` (`ON` is reserved, so no role is named that unquoted).
pub(super) fn role_grant_form(tokens: &[TokenWithSpan]) -> Option<bool> {
    let mut words = tokens.iter().filter_map(|t| match &t.token {
        Token::Whitespace(_) => None,
        Token::Word(w) if w.quote_style.is_none() => Some(Some(w.value.to_ascii_uppercase())),
        _ => Some(None),
    });
    let grant = match words.next()?.as_deref() {
        Some("GRANT") => true,
        Some("REVOKE") => false,
        _ => return None,
    };
    let mut has_on = false;
    let mut has_to = false;
    for w in words {
        match w.as_deref() {
            Some("ON") => has_on = true,
            Some("TO") if grant => has_to = true,
            Some("FROM") if !grant => has_to = true,
            _ => {}
        }
    }
    (!has_on && has_to).then_some(grant)
}

/// gram.y `privilege` where it names a role: `ColId`, or one of the reserved words that are privileges, with an
/// optional column list (refused when the statement runs).
fn granted_role(cx: &mut Cx<'_>) -> Result<GrantedRole> {
    let t = cx.peek();
    let mut name = cx.ident()?;
    if let (Token::Word(w), None) = (&t.token, name.quote_style) {
        let lower = w.value.to_ascii_lowercase();
        if lower == "alter" && cx.word("SYSTEM") {
            name.value = "alter system".to_string();
            return Ok(GrantedRole { name, columns: false });
        }
        if crate::strict_check::NON_COLID_KEYWORDS.contains(&lower.as_str())
            && !matches!(lower.as_str(), "select" | "references" | "create")
        {
            return Err(cx.fail_at(&t));
        }
    }
    let columns = cx.token(&Token::LParen);
    if columns {
        cx.comma_list(|c| c.ident())?;
        cx.expect_token(&Token::RParen)?;
    }
    Ok(GrantedRole { name, columns })
}

/// gram.y `privilege_list` of role names. `ALL [PRIVILEGES]` starts the other forms of the statement, which go on
/// with `ON`.
fn granted_roles(cx: &mut Cx<'_>) -> Result<Vec<GrantedRole>> {
    if cx.word("ALL") {
        cx.word("PRIVILEGES");
        return Err(cx.fail_here());
    }
    cx.comma_list(granted_role)
}

/// `GRANT role, ... TO role, ... [WITH option, ...] [GRANTED BY role]` and
/// `REVOKE [name OPTION FOR] role, ... FROM role, ... [GRANTED BY role] [CASCADE | RESTRICT]`.
pub(super) fn parse_grant_role(cx: &mut Cx<'_>, grant: bool) -> Result<ExtraStatement> {
    cx.expect_word(if grant { "GRANT" } else { "REVOKE" })?;
    if grant {
        let roles = granted_roles(cx)?;
        cx.expect_word("TO")?;
        let grantees = role_list(cx)?;
        let mut options = Vec::new();
        if cx.word("WITH") {
            options = cx.comma_list(|c| {
                let name = c.ident()?;
                let value = if c.word("OPTION") || c.word("TRUE") {
                    true
                } else if c.word("FALSE") {
                    false
                } else {
                    return Err(c.fail_here());
                };
                Ok((name, value))
            })?;
        }
        let grantor = parse_granted_by(cx)?;
        cx.finish()?;
        return Ok(ExtraStatement::GrantRole { roles, grantees, options, grantor });
    }
    // `REVOKE name OPTION FOR role ..` versus `REVOKE role [, role ...] ..`: the word after the name decides.
    let mut option_for = None;
    if is_word(&cx.p.peek_nth_token(1), "OPTION") {
        // `REVOKE GRANT OPTION FOR` takes privileges on an object, so `ON` is missing.
        if cx.word("GRANT") {
            cx.expect_word("OPTION")?;
            cx.expect_word("FOR")?;
            granted_roles(cx)?;
            return Err(cx.fail_here());
        }
        option_for = Some(granted_role(cx)?.name);
        cx.expect_word("OPTION")?;
        cx.expect_word("FOR")?;
    }
    let roles = granted_roles(cx)?;
    cx.expect_word("FROM")?;
    let grantees = role_list(cx)?;
    let grantor = parse_granted_by(cx)?;
    let cascade = if cx.word("CASCADE") {
        true
    } else {
        cx.word("RESTRICT");
        false
    };
    cx.finish()?;
    Ok(ExtraStatement::RevokeRole { option_for, roles, grantees, grantor, cascade })
}

/// gram.y `opt_granted_by`.
pub(super) fn parse_granted_by(cx: &mut Cx<'_>) -> Result<Option<Ident>> {
    if cx.word("GRANTED") {
        cx.expect_word("BY")?;
        return Ok(Some(role_spec(cx)?));
    }
    Ok(None)
}
