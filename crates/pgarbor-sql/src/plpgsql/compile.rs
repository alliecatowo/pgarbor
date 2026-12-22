//! What a PL/pgSQL body is compiled against (PG `pl_comp.c`, `pl_funcs.c`): the result and the variables of
//! the routine, the names in scope at each point of the body, and the types of the catalog.
//!
//! The parser ([`super::parse`]) asks for them while it reads, so that a body with several mistakes reports
//! the one PostgreSQL meets first.
use pgarbor_catalog::model::{ArgMode, FuncKind, Function};
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::names::{format_type, parse_type_string};
use pgarbor_types::{oids, registry};

/// The type of a variable, as far as compilation depends on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VarType {
    pub oid: Oid,
    /// A row: `record`, a composite type, or a domain over one.
    pub record: bool,
}

impl VarType {
    pub fn of(env: &CatalogEnv, oid: Oid) -> VarType {
        let base = registry::base_type(env, oid);
        let composite = registry::type_info(env, base).is_ok_and(|t| t.typtype == b'c');
        VarType { oid, record: oid == oids::RECORD || composite }
    }
}

/// How RETURN works in a routine (PG `fn_retset`, `fn_rettype`, `out_param_varno`, `fn_prokind`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResultShape {
    pub set: bool,
    pub void: bool,
    pub out: bool,
    pub procedure: bool,
}

/// A routine as its body sees it.
#[derive(Clone, Debug)]
pub struct Routine {
    pub name: String,
    pub shape: ResultShape,
    /// Its variables with all their names: parameters, then those of a trigger, then FOUND.
    pub vars: Vec<(Vec<String>, Oid)>,
}

impl Routine {
    /// The code of a DO statement.
    pub fn inline() -> Routine {
        Routine {
            name: "inline_code_block".to_string(),
            shape: ResultShape { void: true, ..ResultShape::default() },
            vars: vec![found()],
        }
    }

    /// `f` called with parameters of these types (one for each of `f.args`) for this result type.
    pub fn called(f: &Function, types: &[Oid], result: Oid) -> Routine {
        let is_out = |mode: ArgMode| matches!(mode, ArgMode::Out | ArgMode::InOut | ArgMode::Table);
        let mut vars: Vec<(Vec<String>, Oid)> = Vec::with_capacity(f.args.len() + 2);
        for (i, arg) in f.args.iter().enumerate() {
            let number = format!("${}", i + 1);
            let names = if arg.name.is_empty() { vec![number] } else { vec![number, arg.name.clone()] };
            vars.push((names, types.get(i).copied().unwrap_or(arg.type_oid)));
        }
        let out = f.args.iter().any(|a| is_out(a.mode));
        let one = |name: &str, ty: Oid| (vec![name.to_string()], ty);
        match f.ret {
            oids::TRIGGER => vars.extend([
                one("new", oids::RECORD),
                one("old", oids::RECORD),
                one("tg_name", oids::NAME),
                one("tg_when", oids::TEXT),
                one("tg_level", oids::TEXT),
                one("tg_op", oids::TEXT),
                one("tg_relid", oids::OID),
                one("tg_relname", oids::NAME),
                one("tg_table_name", oids::NAME),
                one("tg_table_schema", oids::NAME),
                one("tg_nargs", oids::INT4),
                one("tg_argv", TEXT_ARRAY),
            ]),
            oids::EVENT_TRIGGER => vars.extend([one("tg_event", oids::TEXT), one("tg_tag", oids::TEXT)]),
            _ if registry::is_polymorphic(f.ret) && !out => vars.push(one("$0", result)),
            _ => {}
        }
        vars.push(found());
        let shape = ResultShape {
            set: f.retset,
            void: matches!(result, oids::VOID | oids::EVENT_TRIGGER),
            out,
            procedure: f.kind == FuncKind::Procedure,
        };
        Routine { name: f.name.clone(), shape, vars }
    }

    /// `f` as `CREATE FUNCTION` checks it: a polymorphic type stands for the one over `integer` (PG
    /// `plpgsql_resolve_polymorphic_argtypes` for a validator).
    pub fn validated(f: &Function) -> Routine {
        let types: Vec<Oid> = f.args.iter().map(|a| validation_type(a.type_oid)).collect();
        Routine::called(f, &types, validation_type(f.ret))
    }
}

const TEXT_ARRAY: Oid = 1009;

fn found() -> (Vec<String>, Oid) {
    (vec!["found".to_string()], oids::BOOL)
}

fn validation_type(ty: Oid) -> Oid {
    const INT4_ARRAY: Oid = 1007;
    const INT4_RANGE: Oid = 3904;
    const INT4_MULTIRANGE: Oid = 4451;
    match ty {
        oids::ANYARRAY | oids::ANYCOMPATIBLEARRAY => INT4_ARRAY,
        oids::ANYRANGE | oids::ANYCOMPATIBLERANGE => INT4_RANGE,
        oids::ANYMULTIRANGE | oids::ANYCOMPATIBLEMULTIRANGE => INT4_MULTIRANGE,
        _ if registry::is_polymorphic(ty) => oids::INT4,
        _ => ty,
    }
}

// ---------------------------------------------------------------- names

/// What a label belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabelKind {
    Block,
    Loop,
    /// The arguments of a cursor.
    Other,
}

#[derive(Clone, Debug)]
pub struct Variable {
    pub name: String,
    pub ty: VarType,
    pub constant: bool,
    /// The argument names of a bound cursor.
    pub cursor: Option<Vec<String>>,
}

#[derive(Debug)]
struct Level {
    label: Option<String>,
    kind: LabelKind,
    names: Vec<(String, usize)>,
}

/// The variables and labels in scope (PG `plpgsql_ns_*`).
#[derive(Debug, Default)]
pub struct Namespace {
    vars: Vec<Variable>,
    levels: Vec<Level>,
}

impl Namespace {
    pub fn push(&mut self, label: Option<String>, kind: LabelKind) {
        self.levels.push(Level { label, kind, names: Vec::new() });
    }

    pub fn pop(&mut self) {
        self.levels.pop();
    }

    pub fn var(&self, idx: usize) -> &Variable {
        &self.vars[idx]
    }

    pub fn var_mut(&mut self, idx: usize) -> &mut Variable {
        &mut self.vars[idx]
    }

    /// A new variable of the innermost level.
    pub fn add(&mut self, name: &str, ty: VarType) -> usize {
        self.vars.push(Variable { name: name.to_string(), ty, constant: false, cursor: None });
        let idx = self.vars.len() - 1;
        self.alias(name, idx);
        idx
    }

    /// Another name for a variable.
    pub fn alias(&mut self, name: &str, idx: usize) {
        if let Some(level) = self.levels.last_mut() {
            level.names.push((name.to_string(), idx));
        }
    }

    pub fn declared_here(&self, name: &str) -> bool {
        self.levels.last().is_some_and(|l| l.names.iter().any(|(n, _)| n == name))
    }

    /// The variable the first one or two of `names` mean, and how many of them. More names than that
    /// select fields, which only a record has (PG `plpgsql_ns_lookup`).
    pub fn lookup(&self, names: &[String]) -> Option<(usize, usize)> {
        let (first, rest) = names.split_first()?;
        let find = |level: &Level, name: &String, selects_field: bool| {
            let mut found = level.names.iter().rev().filter(|(n, _)| n == name);
            found.find(|(_, i)| !selects_field || self.vars[*i].ty.record).map(|(_, i)| *i)
        };
        for level in self.levels.iter().rev() {
            if let Some(idx) = find(level, first, !rest.is_empty()) {
                return Some((idx, 1));
            }
            if let Some((second, fields)) = rest.split_first() {
                if level.label.as_ref() == Some(first) {
                    if let Some(idx) = find(level, second, !fields.is_empty()) {
                        return Some((idx, 2));
                    }
                }
            }
        }
        None
    }

    pub fn label(&self, name: &str) -> Option<LabelKind> {
        self.levels.iter().rev().find(|l| l.label.as_deref() == Some(name)).map(|l| l.kind)
    }

    pub fn in_loop(&self) -> bool {
        self.levels.iter().any(|l| l.kind == LabelKind::Loop)
    }
}

// ---------------------------------------------------------------- types

/// The type a declaration names (PG `parse_datatype`). An error may have a position in `text`.
pub fn named_type(env: &CatalogEnv, text: &str) -> Result<VarType> {
    let words = text.trim_start();
    let setof = words.get(..5).is_some_and(|w| w.eq_ignore_ascii_case("setof"));
    if setof && words[5..].starts_with(|c: char| c.is_ascii_whitespace()) {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("invalid type name \"{text}\"")));
    }
    Ok(VarType::of(env, parse_type_string(env, text)?.oid))
}

/// `[schema.]relation.column%TYPE`.
pub fn column_type(env: &CatalogEnv, relation: &[String], column: &str) -> Result<VarType> {
    let rel = find_relation(env, relation)?;
    match rel.column_by_name(column) {
        Some(c) => Ok(VarType::of(env, c.type_id.oid)),
        None => Err(PgError::new(
            SqlState::UNDEFINED_COLUMN,
            format!("column \"{column}\" of relation \"{}\" does not exist", rel.name),
        )),
    }
}

/// `[schema.]relation%ROWTYPE`.
pub fn row_type(env: &CatalogEnv, relation: &[String]) -> Result<VarType> {
    let rel = find_relation(env, relation)?;
    if rel.rowtype == 0 {
        return Err(PgError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("relation \"{}\" does not have a composite type", rel.name),
        ));
    }
    Ok(VarType { oid: rel.rowtype, record: true })
}

fn find_relation<'e>(env: &'e CatalogEnv, name: &[String]) -> Result<&'e pgarbor_catalog::model::Relation> {
    let find = |schema: Option<&str>, table: &str| {
        env.resolve_relation(schema, table).map_err(|e| match e.sqlstate {
            SqlState::UNDEFINED_TABLE => env.missing_relation(schema, table),
            _ => e,
        })
    };
    match name {
        [table] => find(None, table),
        [schema, table] => find(Some(schema), table),
        _ => Err(PgError::new(
            SqlState::SYNTAX_ERROR,
            format!("improper relation name (too many dotted names): {}", name.join(".")),
        )),
    }
}

/// The array over `ty`, which stays as it is when it is one.
pub fn array_of(env: &CatalogEnv, ty: VarType) -> Result<VarType> {
    if registry::type_info(env, ty.oid).is_ok_and(|t| t.is_array()) {
        return Ok(ty);
    }
    match registry::array_type_of(env, ty.oid) {
        Some(oid) => Ok(VarType { oid, record: false }),
        None => Err(PgError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("could not find array type for data type {}", format_type(env, ty.oid, -1)?),
        )),
    }
}

/// Why no variable can have type `ty` (PG `plpgsql_build_variable`).
pub fn check_variable_type(env: &CatalogEnv, name: &str, ty: VarType) -> Result<()> {
    if ty.record || registry::type_info(env, ty.oid)?.typtype != b'p' {
        return Ok(());
    }
    Err(PgError::new(
        SqlState::FEATURE_NOT_SUPPORTED,
        format!("variable \"{name}\" has pseudo-type {}", format_type(env, ty.oid, -1)?),
    ))
}

/// Why `COLLATE` does not apply to `ty`; the caller has found the collation.
pub fn check_collatable(env: &CatalogEnv, ty: VarType) -> Result<()> {
    if registry::type_info(env, ty.oid)?.collation != 0 {
        return Ok(());
    }
    Err(PgError::new(
        SqlState::DATATYPE_MISMATCH,
        format!("collations are not supported by type {}", format_type(env, ty.oid, -1)?),
    ))
}
