//! Sequence, domain, database, materialized view, tablespace, and reloption parsers.
use super::role::role_list;
use super::routine;
use super::{
    dotted_name, is_eof, is_word, parse_drop_behavior, parse_if_exists, role_spec, unsupported,
    var_value, Cx, Parsed,
};
use crate::diag;
use crate::extra_stmt::{
    AlterDatabaseAction, AlterDomainAction, AlterMatViewAction, AlterSequenceAction,
    AlterTablespaceAction, ColumnAttrAction, DatabaseOption, DatabaseOptionValue, ExtraStatement,
    MatViewCmd, RelOptionAction, RoutineSetting, SequenceOptionAst,
};
use crate::source::SourceMap;
use pgarbor_catalog::ddl::tablespace::MovedKind;
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::Ident;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Token, TokenWithSpan};

/// The items of a parenthesized per-column option list (`(n = v, ..)`). A value in `RESET (..)` is refused later.
pub(crate) fn column_option_list(tokens: Vec<TokenWithSpan>, src: &SourceMap) -> Result<Vec<String>> {
    let dialect = PostgreSqlDialect {};
    let mut cx = Cx {
        p: crate::nesting::parser(&dialect, tokens.clone())?,
        tokens,
        src,
    };
    cx.expect_token(&Token::LParen)?;
    let items = cx.comma_list(|c| reloption_def(c))?;
    cx.expect_token(&Token::RParen)?;
    cx.finish()?;
    Ok(items)
}

/// PG `AlterSeqStmt` (`ALTER SEQUENCE [IF EXISTS] qualified_name SeqOptList`) plus the sequence
/// forms of `AlterTableStmt` (RENAME TO, OWNER TO, SET SCHEMA, SET LOGGED/UNLOGGED).
pub(super) fn parse_alter_sequence(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("SEQUENCE")?;
    let if_exists = parse_if_exists(cx)?;
    let name = cx.object_name()?;
    let action = if cx.word("RENAME") {
        cx.expect_word("TO")?;
        AlterSequenceAction::RenameTo(cx.ident()?)
    } else if cx.word("OWNER") {
        cx.expect_word("TO")?;
        AlterSequenceAction::OwnerTo(role_spec(cx)?)
    } else if cx.word("SET") {
        if cx.word("SCHEMA") {
            AlterSequenceAction::SetSchema(cx.ident()?)
        } else if cx.word("LOGGED") {
            AlterSequenceAction::SetLogged(true)
        } else if cx.word("UNLOGGED") {
            AlterSequenceAction::SetLogged(false)
        } else {
            return Err(cx.fail_here());
        }
    } else {
        match seq_options(cx, false)? {
            Parsed::Value(opts) => {
                if opts.is_empty() {
                    return Err(cx.fail_here());
                }
                AlterSequenceAction::Options(opts)
            }
            Parsed::Unsupported(feature) => return Ok(unsupported(feature)),
        }
    };
    cx.finish()?;
    Ok(ExtraStatement::AlterSequence { if_exists, name, action })
}

/// PG `CreateSeqStmt`: `CREATE OptTemp SEQUENCE [IF NOT EXISTS] qualified_name OptSeqOptList`. The
/// options come in any order (`SeqOptElem`); repeats are a binder error (42601).
pub(super) fn parse_create_sequence(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("CREATE")?;
    let (mut temporary, mut unlogged) = (false, false);
    loop {
        if cx.word("GLOBAL") || cx.word("LOCAL") {
            continue;
        } else if cx.word("TEMP") || cx.word("TEMPORARY") {
            temporary = true;
        } else if cx.word("UNLOGGED") {
            unlogged = true;
        } else {
            break;
        }
    }
    cx.expect_word("SEQUENCE")?;
    let if_not_exists = if cx.word("IF") {
        cx.expect_word("NOT")?;
        cx.expect_word("EXISTS")?;
        true
    } else {
        false
    };
    let name = cx.object_name()?;
    let options = match seq_options(cx, true)? {
        Parsed::Value(o) => o,
        Parsed::Unsupported(feature) => return Ok(unsupported(feature)),
    };
    cx.finish()?;
    Ok(ExtraStatement::CreateSequence { temporary, unlogged, if_not_exists, name, options })
}

/// Is the next token the start of a `NumericOnly`?
fn starts_numeric(cx: &Cx<'_>) -> bool {
    matches!(cx.peek().token, Token::Number(..) | Token::Plus | Token::Minus)
}

/// PG `SeqOptList` items, in written order, until a token that is not a sequence option (the
/// caller's `finish` reports it). `LOGGED`, `UNLOGGED` and `SEQUENCE NAME` are grammar items PG
/// accepts in this list but PGArbor does not implement.
fn seq_options(cx: &mut Cx<'_>, for_create: bool) -> Result<Parsed<Vec<SequenceOptionAst>>> {
    let mut out = Vec::new();
    loop {
        if is_eof(&cx.peek()) {
            break;
        }
        if cx.word("AS") {
            out.push(SequenceOptionAst::As(cx.data_type()?));
        } else if cx.word("CACHE") {
            out.push(SequenceOptionAst::Cache(cx.numeric()?));
        } else if cx.word("CYCLE") {
            out.push(SequenceOptionAst::Cycle(true));
        } else if cx.word("NO") {
            if cx.word("CYCLE") {
                out.push(SequenceOptionAst::Cycle(false));
            } else if cx.word("MAXVALUE") {
                out.push(SequenceOptionAst::MaxValue(None));
            } else if cx.word("MINVALUE") {
                out.push(SequenceOptionAst::MinValue(None));
            } else {
                return Err(cx.fail_here());
            }
        } else if cx.word("INCREMENT") {
            cx.word("BY");
            out.push(SequenceOptionAst::IncrementBy(cx.numeric()?));
        } else if cx.word("MAXVALUE") {
            out.push(SequenceOptionAst::MaxValue(Some(cx.numeric()?)));
        } else if cx.word("MINVALUE") {
            out.push(SequenceOptionAst::MinValue(Some(cx.numeric()?)));
        } else if cx.word("OWNED") {
            cx.expect_word("BY")?;
            // `OWNED BY NONE` (a single unqualified word NONE, sequence.c) detaches the sequence.
            let none = is_word(&cx.peek(), "NONE") && !matches!(cx.p.peek_nth_token(1).token, Token::Period);
            if none {
                cx.p.next_token();
                out.push(SequenceOptionAst::OwnedBy(None));
            } else {
                out.push(SequenceOptionAst::OwnedBy(Some(cx.object_name()?)));
            }
        } else if cx.word("START") {
            cx.word("WITH");
            out.push(SequenceOptionAst::StartWith(cx.numeric()?));
        } else if cx.word("RESTART") {
            if cx.word("WITH") || starts_numeric(cx) {
                out.push(SequenceOptionAst::Restart(Some(cx.numeric()?)));
            } else {
                out.push(SequenceOptionAst::Restart(None));
            }
        } else if cx.word("LOGGED") {
            if !for_create {
                return Ok(Parsed::Unsupported("ALTER SEQUENCE ... LOGGED"));
            }
            out.push(SequenceOptionAst::Logged(true));
        } else if cx.word("UNLOGGED") {
            if !for_create {
                return Ok(Parsed::Unsupported("ALTER SEQUENCE ... UNLOGGED"));
            }
            out.push(SequenceOptionAst::Logged(false));
        } else if cx.word("SEQUENCE") {
            if !for_create {
                return Ok(Parsed::Unsupported("ALTER SEQUENCE ... SEQUENCE NAME"));
            }
            cx.expect_word("NAME")?;
            cx.object_name()?;
            out.push(SequenceOptionAst::SequenceName);
        } else {
            break;
        }
    }
    Ok(Parsed::Value(out))
}

/// PG `AlterDomainStmt`: SET/DROP DEFAULT, SET/DROP NOT NULL, ADD [CONSTRAINT n] CHECK (expr)
/// [NOT VALID], DROP CONSTRAINT [IF EXISTS], RENAME CONSTRAINT, VALIDATE CONSTRAINT, RENAME TO,
/// OWNER TO, SET SCHEMA.
/// `CHECK constraints cannot be marked ENFORCED` / `NOT ENFORCED` at the attribute, for ALTER DOMAIN.
fn domain_check_enforceability_error(cx: &Cx<'_>, attr: &TokenWithSpan, what: &str) -> PgError {
    let mut e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("CHECK constraints cannot be marked {what}"));
    e.position = cx.src.pos_of_span(attr.span);
    e
}

pub(super) fn parse_alter_domain(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("DOMAIN")?;
    let name = cx.object_name()?;
    let action = if cx.word("SET") {
        if cx.word("DEFAULT") {
            AlterDomainAction::SetDefault(cx.expr()?)
        } else if cx.word("NOT") {
            cx.expect_word("NULL")?;
            AlterDomainAction::SetNotNull
        } else if cx.word("SCHEMA") {
            AlterDomainAction::SetSchema(cx.ident()?)
        } else {
            return Err(cx.fail_here());
        }
    } else if cx.word("DROP") {
        if cx.word("DEFAULT") {
            AlterDomainAction::DropDefault
        } else if cx.word("NOT") {
            cx.expect_word("NULL")?;
            AlterDomainAction::DropNotNull
        } else if cx.word("CONSTRAINT") {
            let if_exists = parse_if_exists(cx)?;
            let cname = cx.ident()?;
            let cascade = parse_drop_behavior(cx);
            AlterDomainAction::DropConstraint { name: cname, if_exists, cascade }
        } else {
            return Err(cx.fail_here());
        }
    } else if cx.word("ADD") {
        let cname = if cx.word("CONSTRAINT") { Some(cx.ident()?) } else { None };
        if cx.word("NOT") {
            cx.expect_word("NULL")?;
            let not = cx.peek();
            if cx.word("NOT") {
                cx.expect_word("VALID")?;
                let mut e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "NOT NULL constraints cannot be marked NOT VALID");
                e.position = cx.src.pos_of_span(not.span);
                return Err(e);
            }
            cx.finish()?;
            return Ok(ExtraStatement::AlterDomain { name, action: AlterDomainAction::AddNotNull { name: cname } });
        }
        if !cx.word("CHECK") {
            // Other domain constraint forms exist in the grammar; PGArbor implements CHECK only.
            if cname.is_some() {
                return Ok(unsupported("ALTER DOMAIN ... ADD constraint other than CHECK"));
            }
            return Err(cx.fail_here());
        }
        cx.expect_token(&Token::LParen)?;
        let expr = cx.expr()?;
        cx.expect_token(&Token::RParen)?;
        // PG gram.y `processCASbits` without an `is_enforced` slot: a domain CHECK cannot be marked
        // ENFORCED or NOT ENFORCED, and the error is reported at that attribute.
        let mut not_valid = false;
        loop {
            let attr = cx.peek();
            if cx.word("NOT") {
                if cx.word("ENFORCED") {
                    return Err(domain_check_enforceability_error(cx, &attr, "NOT ENFORCED"));
                }
                cx.expect_word("VALID")?;
                not_valid = true;
            } else if cx.word("ENFORCED") {
                return Err(domain_check_enforceability_error(cx, &attr, "ENFORCED"));
            } else {
                break;
            }
        }
        AlterDomainAction::AddCheck { name: cname, expr, not_valid }
    } else if cx.word("RENAME") {
        if cx.word("CONSTRAINT") {
            let old = cx.ident()?;
            cx.expect_word("TO")?;
            let new = cx.ident()?;
            AlterDomainAction::RenameConstraint { old, new }
        } else {
            cx.expect_word("TO")?;
            AlterDomainAction::RenameTo(cx.ident()?)
        }
    } else if cx.word("VALIDATE") {
        cx.expect_word("CONSTRAINT")?;
        AlterDomainAction::ValidateConstraint(cx.ident()?)
    } else if cx.word("OWNER") {
        cx.expect_word("TO")?;
        AlterDomainAction::OwnerTo(role_spec(cx)?)
    } else {
        return Err(cx.fail_here());
    };
    cx.finish()?;
    Ok(ExtraStatement::AlterDomain { name, action })
}

/// gram.y `SetResetClause`: a setting stored for a role or a database.
pub(super) fn stored_setting(cx: &mut Cx<'_>) -> Result<Parsed<RoutineSetting>> {
    if cx.word("RESET") {
        return Ok(Parsed::Value(routine::reset_clause(cx)?));
    }
    cx.expect_word("SET")?;
    let (first, next) = (cx.peek(), cx.p.peek_nth_token(1));
    if is_word(&first, "TRANSACTION") && !routine::starts_assignment(&next) {
        return Ok(Parsed::Unsupported("SET TRANSACTION as a stored setting"));
    }
    if is_word(&first, "SESSION") && is_word(&next, "CHARACTERISTICS") {
        return Ok(Parsed::Unsupported("SET SESSION CHARACTERISTICS as a stored setting"));
    }
    if is_word(&first, "CATALOG") && routine::is_string(&next) {
        let e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "current database cannot be changed");
        return Err(diag::with_position(e, cx.src.pos_of_span(next.span)));
    }
    Ok(Parsed::Value(routine::set_clause(cx)?))
}

/// The value of a CREATE DATABASE option: gram.y `NumericOnly` or `opt_boolean_or_string`.
fn database_option_value(cx: &mut Cx<'_>) -> Result<DatabaseOptionValue> {
    let first = cx.peek();
    if let Token::Word(w) = &first.token {
        let text = if w.quote_style.is_some() { w.value.clone() } else { w.value.to_ascii_lowercase() };
        cx.p.next_token();
        return Ok(DatabaseOptionValue::Text(text));
    }
    if let Some(s) = cx.string_const() {
        return Ok(DatabaseOptionValue::Text(s));
    }
    let negative = cx.token(&Token::Minus);
    if !negative {
        cx.token(&Token::Plus);
    }
    let number = cx.peek();
    let Token::Number(digits, _) = &number.token else {
        return Err(cx.fail_at(&number));
    };
    cx.p.next_token();
    let text = if negative { format!("-{digits}") } else { digits.clone() };
    Ok(match text.parse::<i32>() {
        Ok(n) => DatabaseOptionValue::Integer(n.into()),
        Err(_) => DatabaseOptionValue::Text(text),
    })
}

/// PG `CreatedbStmt`: any identifier is an option name (the binder rejects unknown ones).
pub(super) fn parse_create_database(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("CREATE")?;
    cx.expect_word("DATABASE")?;
    let name = cx.ident()?;
    let options = createdb_options(cx)?;
    Ok(ExtraStatement::CreateDatabase { name, options })
}

/// PG `[WITH] createdb_opt_list`, up to the end of the statement.
fn createdb_options(cx: &mut Cx<'_>) -> Result<Vec<DatabaseOption>> {
    cx.word("WITH");
    let mut options = Vec::new();
    while !is_eof(&cx.peek()) {
        let pos = cx.src.pos_of_span(cx.peek().span);
        let name = if cx.word("CONNECTION") {
            cx.expect_word("LIMIT")?;
            "connection_limit".to_string()
        } else {
            let id = cx.ident()?;
            if id.quote_style.is_some() { id.value } else { id.value.to_ascii_lowercase() }
        };
        cx.token(&Token::Eq);
        let value = if cx.word("DEFAULT") { DatabaseOptionValue::Default } else { database_option_value(cx)? };
        options.push(DatabaseOption { name, value, pos });
    }
    Ok(options)
}

/// PG `AlterDatabaseStmt` (RENAME TO is `RenameStmt`, OWNER TO is `AlterOwnerStmt`), the
/// `alterdb_opt_item` list, and `AlterDatabaseSetStmt` (SET / RESET).
pub(super) fn parse_alter_database(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("DATABASE")?;
    let name = cx.ident()?;
    let action = if cx.word("RENAME") {
        cx.expect_word("TO")?;
        AlterDatabaseAction::RenameTo(cx.ident()?)
    } else if cx.word("OWNER") {
        cx.expect_word("TO")?;
        AlterDatabaseAction::OwnerTo(role_spec(cx)?)
    } else if is_word(&cx.peek(), "SET") && is_word(&cx.p.peek_nth_token(1), "TABLESPACE") {
        cx.expect_word("SET")?;
        cx.expect_word("TABLESPACE")?;
        AlterDatabaseAction::SetTablespace(cx.ident()?)
    } else if is_word(&cx.peek(), "SET") || is_word(&cx.peek(), "RESET") {
        match stored_setting(cx)? {
            Parsed::Value(change) => AlterDatabaseAction::Setting(change),
            Parsed::Unsupported(feature) => return Ok(unsupported(feature)),
        }
    } else if cx.word("REFRESH") {
        cx.expect_word("COLLATION")?;
        cx.expect_word("VERSION")?;
        AlterDatabaseAction::RefreshCollationVersion
    } else {
        AlterDatabaseAction::Options(createdb_options(cx)?)
    };
    cx.finish()?;
    Ok(ExtraStatement::AlterDatabase { name, action })
}

/// `ALTER MATERIALIZED VIEW [IF EXISTS] name action [, action ...]` (PG `AlterTableStmt` with
/// `OBJECT_MATVIEW`). `RENAME [COLUMN] / RENAME TO`, `SET SCHEMA` and `OWNER TO` are single actions;
/// the storage-parameter, column-attribute and CLUSTER subcommands form a comma-separated list.
/// Subcommands PGArbor does not implement are reported as unsupported.
pub(super) fn parse_alter_matview(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    cx.expect_word("MATERIALIZED")?;
    cx.expect_word("VIEW")?;
    let if_exists = parse_if_exists(cx)?;
    let name = cx.object_name()?;
    if cx.word("RENAME") {
        let action = if cx.word("TO") {
            AlterMatViewAction::RenameTo(cx.ident()?)
        } else {
            cx.word("COLUMN");
            let old = cx.ident()?;
            cx.expect_word("TO")?;
            let new = cx.ident()?;
            AlterMatViewAction::RenameColumn { old, new }
        };
        cx.finish()?;
        return Ok(ExtraStatement::AlterMaterializedView { if_exists, name, action });
    }
    if cx.word("OWNER") {
        cx.expect_word("TO")?;
        let action = AlterMatViewAction::OwnerTo(role_spec(cx)?);
        cx.finish()?;
        return Ok(ExtraStatement::AlterMaterializedView { if_exists, name, action });
    }
    let items = cx.comma_list(|c| matview_item(c))?;
    if let Some(feature) = items.iter().find_map(|i| match i {
        MatViewItem::Unsupported(f) => Some(*f),
        _ => None,
    }) {
        while !is_eof(&cx.peek()) {
            cx.p.next_token();
        }
        return Ok(unsupported(feature));
    }
    cx.finish()?;
    if let [MatViewItem::SetSchema(schema)] = items.as_slice() {
        let action = AlterMatViewAction::SetSchema(schema.clone());
        return Ok(ExtraStatement::AlterMaterializedView { if_exists, name, action });
    }
    let mut cmds = Vec::with_capacity(items.len());
    for item in items {
        match item {
            MatViewItem::Cmd(cmd) => cmds.push(cmd),
            // `SET SCHEMA` cannot be combined with other subcommands (PG grammar).
            MatViewItem::SetSchema(_) => return Err(cx.fail_here()),
            MatViewItem::Unsupported(_) => return Err(cx.fail_here()),
        }
    }
    Ok(ExtraStatement::AlterMaterializedViewCmds { if_exists, name, cmds })
}

/// One comma-separated item of `ALTER MATERIALIZED VIEW`: a bound subcommand, `SET SCHEMA` (standalone
/// only), or a form PGArbor does not implement (reported by its feature text).
enum MatViewItem {
    Cmd(MatViewCmd),
    SetSchema(Ident),
    Unsupported(&'static str),
}

/// One subcommand of `ALTER MATERIALIZED VIEW` (PG `alter_table_cmd`): `CLUSTER ON`, `SET WITHOUT
/// CLUSTER`, `SET (..)`, `RESET (..)`, `ALTER [COLUMN] c ...`; `SET SCHEMA` is standalone.
fn matview_item(cx: &mut Cx<'_>) -> Result<MatViewItem> {
    if cx.word("CLUSTER") {
        cx.expect_word("ON")?;
        return Ok(MatViewItem::Cmd(MatViewCmd::ClusterOn(Some(cx.ident()?))));
    }
    if cx.word("ALTER") {
        cx.word("COLUMN");
        let column = cx.ident()?;
        let action = column_attr_action(cx)?;
        return Ok(MatViewItem::Cmd(MatViewCmd::Column { column, action }));
    }
    if cx.word("RESET") {
        cx.expect_token(&Token::LParen)?;
        let names = cx.comma_list(|c| reloption_def(c))?;
        cx.expect_token(&Token::RParen)?;
        return Ok(MatViewItem::Cmd(MatViewCmd::Options(RelOptionAction::ResetOptions(names))));
    }
    if cx.word("NO") || cx.word("DEPENDS") {
        // `DEPENDS ON EXTENSION` / `NO DEPENDS ON EXTENSION`: extension dependencies are not tracked.
        return Ok(MatViewItem::Unsupported("ALTER MATERIALIZED VIEW ... DEPENDS ON EXTENSION"));
    }
    cx.expect_word("SET")?;
    if cx.word("SCHEMA") {
        return Ok(MatViewItem::SetSchema(cx.ident()?));
    }
    if cx.word("WITHOUT") {
        cx.expect_word("CLUSTER")?;
        return Ok(MatViewItem::Cmd(MatViewCmd::ClusterOn(None)));
    }
    if cx.word("ACCESS") {
        cx.expect_word("METHOD")?;
        let name = if cx.word("DEFAULT") { None } else { Some(cx.ident()?) };
        return Ok(MatViewItem::Cmd(MatViewCmd::AccessMethod(name)));
    }
    if cx.word("TABLESPACE") {
        return Ok(MatViewItem::Cmd(MatViewCmd::Tablespace(cx.ident()?)));
    }
    cx.expect_token(&Token::LParen)?;
    let options = cx.comma_list(|c| reloption_def(c))?;
    cx.expect_token(&Token::RParen)?;
    Ok(MatViewItem::Cmd(MatViewCmd::Options(RelOptionAction::SetOptions(options))))
}

/// The action after `ALTER [COLUMN] c` in `ALTER MATERIALIZED VIEW` (PG `AT_SetStatistics`,
/// `AT_SetStorage`, `AT_SetCompression`, `AT_SetOptions`, `AT_ResetOptions`).
fn column_attr_action(cx: &mut Cx<'_>) -> Result<ColumnAttrAction> {
    if cx.word("RESET") {
        cx.expect_token(&Token::LParen)?;
        let names = cx.comma_list(|c| reloption_def(c))?;
        cx.expect_token(&Token::RParen)?;
        return Ok(ColumnAttrAction::ResetOptions(names));
    }
    cx.expect_word("SET")?;
    if cx.word("STATISTICS") {
        return Ok(ColumnAttrAction::Statistics(cx.signed_int()?));
    }
    if cx.word("STORAGE") {
        return Ok(ColumnAttrAction::Storage(cx.ident()?));
    }
    if cx.word("COMPRESSION") {
        let method = if cx.word("DEFAULT") { Ident::new("default") } else { cx.ident()? };
        return Ok(ColumnAttrAction::Compression(method));
    }
    cx.expect_token(&Token::LParen)?;
    let options = cx.comma_list(|c| reloption_def(c))?;
    cx.expect_token(&Token::RParen)?;
    Ok(ColumnAttrAction::Options(options))
}

/// `CREATE`, `DROP` and `ALTER TABLESPACE` (gram.y `CreateTableSpaceStmt`, `DropTableSpaceStmt`,
/// `AlterTblSpcStmt` and the rename and owner forms).
pub(super) fn parse_tablespace(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    let statement = if cx.word("CREATE") {
        cx.expect_word("TABLESPACE")?;
        let name = cx.ident()?;
        let owner = if cx.word("OWNER") { Some(role_spec(cx)?) } else { None };
        cx.expect_word("LOCATION")?;
        let location = cx.string_const().ok_or_else(|| cx.fail_here())?;
        let options = if cx.word("WITH") { tablespace_options(cx)? } else { Vec::new() };
        ExtraStatement::CreateTablespace { name, owner, location, options }
    } else if cx.word("DROP") {
        cx.expect_word("TABLESPACE")?;
        let if_exists = parse_if_exists(cx)?;
        ExtraStatement::DropTablespace { name: cx.ident()?, if_exists }
    } else {
        cx.expect_word("ALTER")?;
        cx.expect_word("TABLESPACE")?;
        let name = cx.ident()?;
        let action = if cx.word("RENAME") {
            cx.expect_word("TO")?;
            AlterTablespaceAction::RenameTo(cx.ident()?)
        } else if cx.word("OWNER") {
            cx.expect_word("TO")?;
            AlterTablespaceAction::OwnerTo(role_spec(cx)?)
        } else if cx.word("SET") {
            AlterTablespaceAction::SetOptions(tablespace_options(cx)?)
        } else {
            cx.expect_word("RESET")?;
            AlterTablespaceAction::ResetOptions(tablespace_options(cx)?)
        };
        ExtraStatement::AlterTablespace { name, action }
    };
    cx.finish()?;
    Ok(statement)
}

fn tablespace_options(cx: &mut Cx<'_>) -> Result<Vec<String>> {
    cx.expect_token(&Token::LParen)?;
    let options = cx.comma_list(|c| reloption_def(c))?;
    cx.expect_token(&Token::RParen)?;
    Ok(options)
}

/// `ALTER {TABLE | INDEX | MATERIALIZED VIEW} ALL IN TABLESPACE from [OWNED BY role, ...] SET TABLESPACE to
/// [NOWAIT]` (gram.y `AlterTableMoveAllStmt`).
pub(super) fn parse_alter_all_in_tablespace(cx: &mut Cx<'_>) -> Result<ExtraStatement> {
    cx.expect_word("ALTER")?;
    let kind = if cx.word("TABLE") {
        MovedKind::Table
    } else if cx.word("INDEX") {
        MovedKind::Index
    } else {
        cx.expect_word("MATERIALIZED")?;
        cx.expect_word("VIEW")?;
        MovedKind::MatView
    };
    cx.expect_word("ALL")?;
    cx.expect_word("IN")?;
    cx.expect_word("TABLESPACE")?;
    let from = cx.ident()?;
    let owners = if cx.word("OWNED") {
        cx.expect_word("BY")?;
        role_list(cx)?
    } else {
        Vec::new()
    };
    cx.expect_word("SET")?;
    cx.expect_word("TABLESPACE")?;
    let to = cx.ident()?;
    let nowait = cx.word("NOWAIT");
    cx.finish()?;
    Ok(ExtraStatement::AlterAllInTablespace { kind, from, owners, to, nowait })
}

/// One subcommand of ALTER INDEX / ALTER VIEW: `RESET (name, ...)`, `SET (name [= value], ...)`, or
/// `SET TABLESPACE name` when `tablespace` is allowed (PG `alter_table_cmd` storage-parameter forms).
pub(super) fn rel_option_action(cx: &mut Cx<'_>, tablespace: bool) -> Result<RelOptionAction> {
    if cx.word("RESET") {
        cx.expect_token(&Token::LParen)?;
        let names = cx.comma_list(|c| reloption_def(c))?;
        cx.expect_token(&Token::RParen)?;
        return Ok(RelOptionAction::ResetOptions(names));
    }
    cx.expect_word("SET")?;
    if tablespace && cx.word("TABLESPACE") {
        return Ok(RelOptionAction::SetTablespace(cx.ident()?));
    }
    cx.expect_token(&Token::LParen)?;
    let options = cx.comma_list(|c| reloption_def(c))?;
    cx.expect_token(&Token::RParen)?;
    Ok(RelOptionAction::SetOptions(options))
}

/// PG `def_elem` of a storage-parameter list: `name [= def_arg]`, returned as `name=value`, or as the
/// bare `name` when there is no value.
pub(super) fn reloption_def(cx: &mut Cx<'_>) -> Result<String> {
    let name = dotted_name(cx)?;
    if !cx.token(&Token::Eq) {
        return Ok(name);
    }
    let value = var_value(cx)?;
    Ok(format!("{name}={value}"))
}
