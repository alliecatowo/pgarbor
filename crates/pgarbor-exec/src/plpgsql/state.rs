//! Interpreter state: variables, scopes, name resolution and assignment (PG `pl_comp.c` namespaces,
//! `exec_assign_value`, `exec_move_row`).
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::plpgsql::{PlOptions, PlTarget, VarConflict};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::datum::Record;
use pgarbor_types::{anon_record, oids, Datum, TypeId};

use crate::context::ExecContext;
use crate::plfunc;
use crate::record_check::RowLayout;

/// One PL/pgSQL variable (scalar, row, record or cursor).
#[derive(Clone, Debug)]
pub struct Var {
    pub name: String,
    /// Declared type (`record` for record variables, a composite OID for row variables).
    pub ty: TypeId,
    pub value: Datum,
    /// Record variables: the field names/types of the current value (`None` = not assigned yet).
    pub rec_fields: Option<Vec<(String, TypeId)>>,
    pub constant: bool,
    pub not_null: bool,
    /// The declared `COLLATE`, or 0: that of the call.
    pub collation: Oid,
    /// Bound cursor declaration (`c CURSOR (args) FOR query`).
    pub cursor: Option<Rc<CursorDecl>>,
    /// The composite type the value is of, with its definition when the value was assigned: the declared type
    /// of a row variable, that of the value in a record variable. `None` for an anonymous row.
    pub layout: Option<RowLayout>,
    /// Retained `(type_oid, natts, version)` of the composite datum last assigned to this variable,
    /// used to detect outdated descriptors on subsequent reassignment (PG `exec_move_row_from_datum`).
    pub retained: Option<(Oid, usize, u64)>,
}

#[derive(Clone, Debug)]
pub struct CursorDecl {
    pub scroll: Option<bool>,
    pub args: Vec<(String, TypeId)>,
    pub query: pgarbor_sql::plpgsql::PlSql,
    /// Variables with an index at or above this were declared after the cursor: not visible to its query.
    pub visible_vars: usize,
}

impl Var {
    /// The value as it leaves the function. A variable holds the live attributes only, a value of a
    /// composite type keeps a place for every dropped one and knows its type.
    pub fn outer_value(&self) -> Datum {
        match (&self.layout, &self.value) {
            (Some(layout), Datum::Record(live)) => layout.outer_value(live),
            _ => self.value.clone(),
        }
    }

    pub fn is_record(&self) -> bool {
        self.ty.oid == oids::RECORD
    }
}

/// A namespace level (a block, or the function's parameter level labeled with the function name).
#[derive(Clone, Debug, Default)]
pub struct Scope {
    pub label: Option<String>,
    pub names: Vec<(String, usize)>,
}

/// A reference to a variable or one field of a row / record variable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VarRef {
    Var(usize),
    Field(usize, String),
}

/// Where an error/notice is attributed in this frame (`estate->err_stmt` / `err_text`).
#[derive(Clone, Debug)]
pub enum ErrSite {
    None,
    Stmt { line: u32, what: &'static str },
    Text(String),
}

/// Loop / block exit signal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Flow {
    Normal,
    Exit(Option<String>),
    Continue(Option<String>),
    Return,
}

/// The state of one PL/pgSQL call frame.
pub struct Interp {
    /// Identifies this frame in the thread's active-frame stack.
    pub frame_id: u64,
    /// `f(integer)` / `inline_code_block` for CONTEXT lines.
    pub sig: String,
    pub fname: String,
    pub fn_oid: Oid,
    /// Collation of the call, or 0: the collatable variables have it unless declared otherwise.
    pub collation: Oid,
    /// The function is STABLE or IMMUTABLE: its statements may not write.
    pub read_only: bool,
    /// The trigger this call runs for, else 0.
    pub trigger_oid: Oid,
    pub options: PlOptions,
    pub vars: Rc<RefCell<Vec<Var>>>,
    pub scopes: Rc<RefCell<Vec<Scope>>>,
    /// Variables of the input parameters in order (`$1..$n`).
    pub param_slots: Vec<usize>,
    pub out_vars: Vec<usize>,
    pub found_var: usize,
    pub ret_type: TypeId,
    /// The caller's column definition list, for a function returning `record` in FROM.
    pub record_desc: Option<Vec<(String, TypeId)>>,
    pub retset: bool,
    pub is_procedure: bool,
    pub is_inline: bool,
    /// Transaction control is not allowed (any call that is not a top-level CALL / DO).
    pub atomic: bool,
    /// Bound statements of the function, looked up on first use.
    pub statements: std::cell::OnceCell<Rc<super::hook::KeptStatements>>,
    /// The query that runs next is that of a cursor or a loop, and is only opened.
    pub opening_cursor: bool,
    /// The cursors `OPEN` has made in this call.
    pub(crate) opened_cursors: Vec<(String, u64)>,
    pub retval: Option<(Datum, TypeId)>,
    /// The columns of the row variable `retval` was read from, when RETURN named one.
    pub retval_fields: Option<Vec<(String, TypeId)>>,
    pub returned: bool,
    pub ret_rows: Vec<Datum>,
    pub row_count: u64,
    pub err_site: ErrSite,
    /// Notices before this index already carry this frame's CONTEXT line.
    pub notice_mark: usize,
    /// Errors being handled (innermost last): `GET STACKED DIAGNOSTICS`, bare `RAISE`.
    pub handling: Vec<PgError>,
    /// CONTEXT of the last error re-thrown by a bare `RAISE`: it is already complete up to this frame.
    pub rethrown_context: Option<String>,
    /// Cursors opened by this frame without a holder outside (closed at exit when unnamed).
    pub local_portals: Vec<String>,
    /// Counter for `<unnamed portal N>` names.
    pub portal_seq: u32,
    /// Variables referenced by the last static statement bound, for `print_strict_params`.
    pub last_refs: Vec<(String, TypeId, Datum)>,
    /// The transition tables this trigger function's own statements can read.
    pub(crate) transition_tables: Rc<crate::triggers::TransitionTables>,
}

thread_local! {
    /// CONTEXT line of every active PL/pgSQL frame on this thread, outermost first, keyed by frame id.
    /// A frame is active from `Interp::new` until it is dropped (PG's error context callback chain).
    static ACTIVE_FRAMES: RefCell<Vec<(u64, String)>> = const { RefCell::new(Vec::new()) };
    static NEXT_FRAME_ID: Cell<u64> = const { Cell::new(1) };
}

impl Drop for Interp {
    fn drop(&mut self) {
        let id = self.frame_id;
        ACTIVE_FRAMES.with(|frames| frames.borrow_mut().retain(|(fid, _)| *fid != id));
    }
}

impl Interp {
    pub fn new(sig: String, fname: String, fn_oid: Oid, options: PlOptions) -> Interp {
        let frame_id = NEXT_FRAME_ID.with(|next| {
            let id = next.get();
            next.set(id + 1);
            id
        });
        let mut interp = Interp {
            frame_id,
            sig,
            fname,
            fn_oid,
            collation: 0,
            read_only: false,
            trigger_oid: 0,
            options,
            vars: Rc::new(RefCell::new(Vec::new())),
            scopes: Rc::new(RefCell::new(Vec::new())),
            param_slots: Vec::new(),
            last_refs: Vec::new(),
            transition_tables: Rc::default(),
            out_vars: Vec::new(),
            found_var: 0,
            ret_type: TypeId::of(oids::VOID),
            record_desc: None,
            retset: false,
            is_procedure: false,
            is_inline: false,
            atomic: true,
            statements: std::cell::OnceCell::new(),
            opening_cursor: false,
            opened_cursors: Vec::new(),
            retval: None,
            retval_fields: None,
            returned: false,
            ret_rows: Vec::new(),
            row_count: 0,
            err_site: ErrSite::None,
            notice_mark: 0,
            handling: Vec::new(),
            rethrown_context: None,
            local_portals: Vec::new(),
            portal_seq: 0,
        };
        let line = interp.site_line();
        ACTIVE_FRAMES.with(|frames| frames.borrow_mut().push((frame_id, line)));
        interp
    }

    /// Set the current error site and publish its CONTEXT line for `context_stack`.
    pub fn set_site(&mut self, site: ErrSite) {
        self.err_site = site;
        let id = self.frame_id;
        let line = self.site_line();
        ACTIVE_FRAMES.with(|frames| {
            if let Some(entry) = frames.borrow_mut().iter_mut().find(|(fid, _)| *fid == id) {
                entry.1 = line;
            }
        });
    }

    /// CONTEXT lines of all active PL/pgSQL frames, innermost first, joined by `\n` (PG_CONTEXT).
    pub fn context_stack(&self) -> String {
        ACTIVE_FRAMES.with(|frames| {
            let frames = frames.borrow();
            frames.iter().rev().map(|(_, line)| line.as_str()).collect::<Vec<_>>().join("\n")
        })
    }

    pub fn conflict(&self) -> VarConflict {
        self.options.variable_conflict.unwrap_or(VarConflict::Error)
    }

    pub fn push_scope(&mut self, label: Option<String>) {
        self.scopes.borrow_mut().push(Scope { label, names: Vec::new() });
    }

    pub fn pop_scope(&mut self) {
        self.scopes.borrow_mut().pop();
    }

    /// Add a new variable to the innermost scope; returns its index.
    pub fn declare_var(&mut self, cx: &ExecContext, name: &str, ty: TypeId, value: Datum) -> Result<usize> {
        let rec_fields = if ty.oid == oids::RECORD { None } else { plfunc::composite_fields(cx, ty.oid) };
        let is_rec = ty.oid == oids::RECORD;
        // A row variable holds the live attributes only.
        let layout = RowLayout::of_type(cx, ty.oid);
        let value = crate::record_check::live_values(cx, ty.oid, value);
        let var = Var {
            layout,
            retained: None,
            name: name.to_string(),
            ty,
            rec_fields: if is_rec { None } else { rec_fields },
            value,
            constant: false,
            not_null: false,
            collation: 0,
            cursor: None,
        };
        let idx = {
            let mut vars = self.vars.borrow_mut();
            vars.push(var);
            vars.len() - 1
        };
        self.add_alias(name, idx);
        Ok(idx)
    }

    /// Make `name` refer to variable `idx` in the innermost scope.
    pub fn add_alias(&mut self, name: &str, idx: usize) {
        if let Some(s) = self.scopes.borrow_mut().last_mut() {
            s.names.push((name.to_string(), idx));
        }
    }

    pub fn declare_found(&mut self, cx: &ExecContext) -> Result<()> {
        self.found_var = self.declare_var(cx, "found", TypeId::BOOL, Datum::Bool(false))?;
        Ok(())
    }

    pub fn set_found(&mut self, v: bool) {
        if let Some(var) = self.vars.borrow_mut().get_mut(self.found_var) {
            var.value = Datum::Bool(v);
        }
    }

    pub fn var_value(&self, idx: usize) -> Datum {
        self.vars.borrow().get(idx).map(Var::outer_value).unwrap_or(Datum::Null)
    }

    pub fn var(&self, idx: usize) -> Option<Var> {
        self.vars.borrow().get(idx).cloned()
    }

    /// Innermost variable named `name`.
    pub fn lookup(&self, name: &str) -> Option<usize> {
        lookup_in(&self.scopes.borrow(), name)
    }

    /// Resolve a (possibly qualified) name (PG `plpgsql_ns_lookup` + record fields).
    pub fn resolve(&self, parts: &[String]) -> Option<VarRef> {
        resolve_parts(&self.scopes.borrow(), &self.vars.borrow(), parts)
    }

    /// Close cursors this frame opened that nobody else can reach (unnamed portals stay open while
    /// the refcursor value may be returned; PG closes portals at transaction end only).
    pub fn close_local_cursors(&mut self) {}

    /// The transition tables end with the call, so the cursors a trigger function with such tables opened end
    /// with it too (18.7 `DropQueryEnvPortals`, CVE-2026-120143).
    pub(crate) fn close_cursors_over_transition_tables(&mut self, cx: &ExecContext) {
        if self.transition_tables.is_empty() {
            return;
        }
        for (name, serial) in std::mem::take(&mut self.opened_cursors) {
            crate::cursors::drop_portal(crate::plpgsql::cursor::session(cx), &name, serial);
        }
    }

    /// Assign `value` (of type `from`) to a target (PG `exec_assign_value`).
    pub fn assign_target(&mut self, cx: &mut ExecContext, target: &PlTarget, value: Datum, from: TypeId) -> Result<()> {
        let r = self.resolve(&target.name).ok_or_else(|| not_a_variable(&target.text))?;
        if !target.subscripts.is_empty() {
            return self.assign_subscripted(cx, &r, target, value, from);
        }
        self.assign_ref(cx, &r, value, from)
    }

    pub fn assign_ref(&mut self, cx: &mut ExecContext, r: &VarRef, value: Datum, from: TypeId) -> Result<()> {
        match r {
            VarRef::Var(idx) => self.assign_var(cx, *idx, value, from),
            VarRef::Field(idx, field) => {
                let from = if from.oid == oids::UNKNOWN && matches!(value, Datum::Text(_)) { TypeId::TEXT } else { from };
                self.assign_field(cx, *idx, field, value, from)
            }
        }
    }

    /// Assign a whole variable.
    pub fn assign_var(&mut self, cx: &mut ExecContext, idx: usize, value: Datum, from: TypeId) -> Result<()> {
        let var = self.var(idx).ok_or_else(|| PgError::internal("PL/pgSQL variable index out of range"))?;
        let of_row = !var.is_record() && var.rec_fields.is_some();
        let (value, from) = match value {
            Datum::Text(_) if of_row && from.oid == oids::UNKNOWN => (plfunc::coerce_value(cx, value, from, var.ty)?, var.ty),
            // Any other variable takes a literal as text.
            value if from.oid == oids::UNKNOWN && matches!(value, Datum::Text(_)) => (value, TypeId::TEXT),
            value => (value, from),
        };
        let in_stamp = match &value {
            Datum::Record(r) => r.stamp().map(|s| (s.type_oid(), r.len(), s.version)),
            _ => None,
        };
        let var_base = pgarbor_types::registry::base_type(&cx.se.env, var.ty.oid);
        let from_base = pgarbor_types::registry::base_type(&cx.se.env, from.oid);
        // PG 18.7 `exec_move_row_from_datum`: assigning a newer-versioned datum into a row/record
        // variable that retained an older descriptor for an altered attribute raises 22P07.
        let newer_for_retained = matches!(
            (var.retained, in_stamp),
            (Some((old_oid, old_natts, old_ver)), Some((in_oid, _, in_ver)))
                if old_oid == in_oid
                    && in_ver > old_ver
                    && cx.se.env.row_version(old_oid, old_natts).is_some_and(|now| now.version > old_ver)
        );
        // Defer deforming an outdated same-type datum until the variable is read (e.g. at RAISE),
        // matching PG 18.7 where `v := r.c` copies the datum before deforming it.
        if of_row && var_base == from_base && !newer_for_retained {
            if let Datum::Record(r) = &value {
                let io = cx.se.io_ctx();
                if matches!(
                    pgarbor_types::record_version::readable(io.env, io.config.composite_mismatch, from.oid, r),
                    Err(e) if e.sqlstate == SqlState(*b"22P07")
                ) {
                    let mut vars = self.vars.borrow_mut();
                    let v = &mut vars[idx];
                    v.value = value;
                    v.layout = None;
                    v.retained = in_stamp;
                    return Ok(());
                }
            }
        }
        let mut value = crate::record_check::readable(cx, from.oid, value)?;
        if let (Some((old_oid, old_natts, old_ver)), Some((in_oid, _, in_ver))) = (var.retained, in_stamp) {
            if old_oid == in_oid
                && in_ver > old_ver
                && cx.se.env.row_version(old_oid, old_natts).is_some_and(|now| now.version > old_ver)
            {
                let err = PgError::new(
                    SqlState(*b"22P07"),
                    "using outdated tuple descriptor when deforming row type",
                )
                .with_hint("See server log for additional details.");
                match cx.se.io_ctx().config.composite_mismatch {
                    pgarbor_types::context::CompositeMismatch::Disabled => {}
                    pgarbor_types::context::CompositeMismatch::Warn => {
                        cx.se.env.record_shapes().warn(err.with_severity(pgarbor_common::Severity::Warning));
                    }
                    _ => return Err(err),
                }
            }
        }
        let layout = RowLayout::of_value(cx, &value);
        // Record and row variables hold the live attributes of a composite type only.
        if var.is_record() || var.rec_fields.is_some() {
            value = crate::record_check::live_values(cx, from.oid, value);
        }
        if var.is_record() {
            // A record takes the value and its row type.
            let fields = match &value {
                // NULL leaves no row type behind (PG `exec_move_row` without a tuple).
                Datum::Null => None,
                // A described record keeps its declared column types; only an undescribed one is
                // typed from its values.
                _ => plfunc::composite_fields(cx, from.oid)
                    .or_else(|| cx.se.env.record_shapes().named_fields(from))
                    .or_else(|| {
                        let types = anon_record::field_types(&cx.se.env, from)?;
                        Some(types.iter().enumerate().map(|(i, t)| (format!("f{}", i + 1), *t)).collect())
                    })
                    .or_else(|| match &value {
                        Datum::Record(values) => record_fields_of(values, from),
                        _ => None,
                    }),
            };
            if !matches!(value, Datum::Record(_) | Datum::Null) {
                return Err(PgError::new(SqlState::DATATYPE_MISMATCH, "cannot assign non-composite value to a record variable"));
            }
            // The shape is that of the value held now, not of the first one.
            let ty = match &fields {
                _ if from.oid == oids::RECORD && !value.is_null() => from,
                Some(fields) => anon_record::record_type(&cx.se.env, fields.iter().map(|(_, t)| *t))?,
                None => TypeId::RECORD,
            };
            let mut vars = self.vars.borrow_mut();
            let v = &mut vars[idx];
            v.value = value;
            v.ty = ty;
            v.rec_fields = fields;
            v.layout = layout;
            v.retained = in_stamp;
            return Ok(());
        }
        if var.rec_fields.is_some() {
            let fields = self.current_fields(cx, idx);
            // Row variable of a composite type: field-wise coercion.
            let new = match value {
                Datum::Null => Datum::Null,
                Datum::Record(vals) => {
                    let src_fields = plfunc::composite_fields(cx, from.oid)
                        .or_else(|| {
                            let types = anon_record::field_types(&cx.se.env, from)?;
                            Some(types.iter().enumerate().map(|(i, t)| (format!("f{}", i + 1), *t)).collect())
                        })
                        .or_else(|| record_fields_of(&vals, from));
                    let mut out = Vec::with_capacity(fields.len());
                    for (i, (_, ft)) in fields.iter().enumerate() {
                        let v = vals.get(i).cloned().unwrap_or(Datum::Null);
                        let st = src_fields.as_ref().and_then(|s| s.get(i)).map(|s| s.1).unwrap_or(*ft);
                        out.push(plfunc::coerce_value(cx, v, st, *ft)?);
                    }
                    Datum::record(out)
                }
                _ => return Err(PgError::new(SqlState::DATATYPE_MISMATCH, "cannot assign non-composite value to a row variable")),
            };
            let mut vars = self.vars.borrow_mut();
            let v = &mut vars[idx];
            v.value = new;
            v.layout = layout.or_else(|| RowLayout::of_type(cx, v.ty.oid));
            v.retained = in_stamp;
            return Ok(());
        }
        let v = plfunc::coerce_value(cx, value, from, var.ty)?;
        if v.is_null() && var.not_null {
            return Err(PgError::new(
                SqlState::NULL_VALUE_NOT_ALLOWED,
                format!("null value cannot be assigned to variable \"{}\" declared NOT NULL", var.name),
            ));
        }
        self.vars.borrow_mut()[idx].value = v;
        Ok(())
    }

    /// `target := expr`, where both are variables that hold a row of the same composite type: the row goes from
    /// one to the other without a check of its version, as long as both know the type by the same attributes (PG
    /// `exec_move_row_from_datum`). `false`: it is another assignment.
    pub fn copy_row_variable(&mut self, cx: &mut ExecContext, target: &PlTarget, expr: &str) -> Result<bool> {
        let name = expr.trim();
        if !target.subscripts.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return Ok(false);
        }
        let (Some(VarRef::Var(to)), Some(VarRef::Var(from))) =
            (self.resolve(&target.name), self.resolve(&[name.to_lowercase()]))
        else {
            return Ok(false);
        };
        let (Some(source), Some(held)) = (self.var(from), self.var(to)) else { return Ok(false) };
        let (Some(layout), Some(fields), Datum::Record(_)) = (&source.layout, &source.rec_fields, &source.value) else {
            return Ok(false);
        };
        let type_oid = layout.type_oid();
        let held_base = pgarbor_types::registry::base_type(&cx.se.env, held.ty.oid);
        if held.not_null || !(held.is_record() || (held.rec_fields.is_some() && held_base == type_oid)) {
            return Ok(false);
        }
        // A variable that was assigned keeps the definition its type had then.
        let kept = match (&held.layout, &held.rec_fields, &held.value) {
            (Some(l), Some(f), Datum::Record(_)) if l.type_oid() == type_oid => Some((l.clone(), f.clone())),
            _ => None,
        };
        let retained = kept.is_some();
        let Some((known, known_fields)) =
            kept.or_else(|| Some((RowLayout::of_type(cx, type_oid)?, plfunc::composite_fields(cx, type_oid)?)))
        else {
            return Ok(false);
        };
        let same_type = |(a, b): (&TypeId, &TypeId)| a.oid == b.oid && (b.typmod < 0 || a.typmod == b.typmod);
        let type_changed = layout.same_places(&known)
            && !fields.iter().map(|f| &f.1).zip(known_fields.iter().map(|f| &f.1)).all(same_type);
        if !layout.same_places(&known) || type_changed {
            // An unassigned `record` variable has no definition to keep, and an unassigned row variable
            // only rejects an in-place attribute type change (`ALTER ATTRIBUTE TYPE`); ADD/DROP goes
            // through normal row coercion.
            if !retained && (held.is_record() || !type_changed) {
                return Ok(false);
            }
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "assigned value is incompatible with the variable's type",
            )
            .with_detail("A variable can retain the type definition established when it was first used."));
        }
        let mut vars = self.vars.borrow_mut();
        let var = &mut vars[to];
        if var.is_record() {
            var.ty = source.ty;
        }
        var.value = source.value.clone();
        var.layout = Some(layout.clone());
        var.rec_fields = Some(known_fields);
        Ok(true)
    }

    /// The fields of row variable `idx`, for a new value: those its type has now (PG `revalidate_rectypeid`).
    pub fn current_fields(&self, cx: &ExecContext, idx: usize) -> Vec<(String, TypeId)> {
        let mut vars = self.vars.borrow_mut();
        let var = &mut vars[idx];
        if var.layout.as_ref().is_some_and(|layout| !layout.is_current(cx)) {
            var.layout = RowLayout::of_type(cx, var.ty.oid);
            var.rec_fields = plfunc::composite_fields(cx, var.ty.oid);
        }
        var.rec_fields.clone().unwrap_or_default()
    }

    fn assign_field(&mut self, cx: &mut ExecContext, idx: usize, field: &str, value: Datum, from: TypeId) -> Result<()> {
        let var = self.var(idx).ok_or_else(|| PgError::internal("PL/pgSQL variable index out of range"))?;
        let fields = match &var.rec_fields {
            Some(f) => f.clone(),
            None => return Err(not_assigned(&var.name)),
        };
        let pos = fields.iter().position(|(n, _)| n == field).ok_or_else(|| no_field(&var.name, field))?;
        let ft = fields[pos].1;
        let v = plfunc::coerce_value(cx, value, from, ft)?;
        let mut vars = self.vars.borrow_mut();
        let target = &mut vars[idx];
        let mut vals = match std::mem::replace(&mut target.value, Datum::Null) {
            Datum::Record(v) => v.into_fields(),
            _ => vec![Datum::Null; fields.len()],
        };
        if vals.len() < fields.len() {
            vals.resize(fields.len(), Datum::Null);
        }
        vals[pos] = v;
        target.value = Datum::record(vals);
        Ok(())
    }

    /// `a[i] := v` / `a[i][j] := v` / `a[lo:hi] := arr`.
    fn assign_subscripted(&mut self, cx: &mut ExecContext, r: &VarRef, target: &PlTarget, value: Datum, from: TypeId) -> Result<()> {
        let (cur, arr_ty) = match r {
            VarRef::Var(idx) => {
                let v = self.var(*idx).ok_or_else(|| PgError::internal("PL/pgSQL variable index out of range"))?;
                (v.value, v.ty)
            }
            VarRef::Field(idx, f) => {
                let (val, ty) = self.field_value(*idx, f)?;
                (val, ty)
            }
        };
        let (base_arr, base_typmod) = pgarbor_types::registry::base_type_and_typmod(&cx.se.env, arr_ty.oid, arr_ty.typmod);
        let elem = pgarbor_types::registry::element_type_of(&cx.se.env, base_arr).unwrap_or(0);
        if elem == 0 {
            return Err(PgError::new(
                SqlState::DATATYPE_MISMATCH,
                format!("cannot subscript type {} because it does not support subscripting", plfunc::type_name(cx, arr_ty)),
            ));
        }
        let mut subs = Vec::with_capacity(target.subscripts.len());
        let mut is_slice = false;
        for s in &target.subscripts {
            if let Some((lo, hi)) = split_slice(&s.text) {
                is_slice = true;
                let lo = if lo.trim().is_empty() { None } else { Some(self.eval_int(cx, lo)?) };
                let hi = if hi.trim().is_empty() { None } else { Some(self.eval_int(cx, hi)?) };
                subs.push((lo, hi.map(|h| h), true));
            } else {
                let i = self.eval_int(cx, &s.text)?;
                subs.push((Some(i), None, false));
            }
        }
        let mut items: Vec<Option<pgarbor_types::array::subscript::Subscript>> = Vec::new();
        for (lo, hi, slice) in subs {
            if slice || is_slice {
                let lo = lo.flatten();
                let hi = hi.flatten();
                items.push(Some(pgarbor_types::array::subscript::Subscript::Slice(lo, hi)));
            } else {
                match lo.flatten() {
                    Some(i) => items.push(Some(pgarbor_types::array::subscript::Subscript::Index(i))),
                    None => {
                        return Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "array subscript in assignment must not be null"));
                    }
                }
            }
        }
        // The element keeps the typmod of the declared array, also through a domain (`numeric(4,2)[]`).
        let elem_ty = TypeId { oid: elem, typmod: base_typmod };
        let v = if is_slice { plfunc::coerce_value(cx, value, from, TypeId::of(base_arr))? } else { plfunc::coerce_value(cx, value, from, elem_ty)? };
        let cur_arr = match &cur {
            Datum::Array(a) => Some(&**a),
            _ => None,
        };
        let new = pgarbor_types::array::subscript::assign(cur_arr, elem, &items, v)?;
        // The whole array is the new value of a domain-typed variable, so the domain's constraints see it (PG
        // assigns the array through `exec_assign_value`).
        let newv = plfunc::check_domain(cx, Datum::Array(Box::new(new)), arr_ty)?;
        match r {
            VarRef::Var(idx) => {
                // The whole variable is assigned again, so a domain type checks its constraints (PG
                // `exec_assign_value` on an array element).
                let ty = self.vars.borrow()[*idx].ty;
                let newv = plfunc::check_domain(cx, newv, ty)?;
                self.vars.borrow_mut()[*idx].value = newv;
                Ok(())
            }
            VarRef::Field(idx, f) => {
                let ft = arr_ty;
                self.assign_field(cx, *idx, f, newv, ft)
            }
        }
    }

    /// Evaluate an integer expression (subscripts).
    fn eval_int(&mut self, cx: &mut ExecContext, text: &str) -> Result<Option<i32>> {
        self.eval_int_inner(cx, text)
    }

    fn eval_int_inner(&mut self, cx: &mut ExecContext, text: &str) -> Result<Option<i32>> {
        let sql = pgarbor_sql::plpgsql::PlSql { text: text.to_string(), offset: 0 };
        let (v, t) = self.eval_expr(cx, &sql, None)?;
        let v = plfunc::coerce_value(cx, v, t, TypeId::INT4)?;
        Ok(match v {
            Datum::Int4(i) => Some(i),
            _ => None,
        })
    }

    /// Value and type of field `f` of row/record variable `idx`.
    pub fn field_value(&self, idx: usize, f: &str) -> Result<(Datum, TypeId)> {
        let vars = self.vars.borrow();
        let v = vars.get(idx).ok_or_else(|| PgError::internal("PL/pgSQL variable index out of range"))?;
        field_of(v, f)
    }
}

/// Field `f` of a row/record variable.
pub fn field_of(v: &Var, f: &str) -> Result<(Datum, TypeId)> {
    let fields = match &v.rec_fields {
        Some(fl) => fl,
        None => return Err(not_assigned(&v.name)),
    };
    let pos = fields.iter().position(|(n, _)| n == f).ok_or_else(|| no_field(&v.name, f))?;
    let ty = fields[pos].1;
    let val = match &v.value {
        Datum::Record(vals) => vals.get(pos).cloned().unwrap_or(Datum::Null),
        _ => Datum::Null,
    };
    Ok((val, ty))
}

/// `lo:hi` at bracket depth 0 of a subscript text.
fn split_slice(text: &str) -> Option<(&str, &str)> {
    let mut depth = 0i32;
    let b = text.as_bytes();
    for (i, &c) in b.iter().enumerate() {
        match c {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            b':' if depth == 0 => {
                if b.get(i + 1) == Some(&b':') || (i > 0 && b[i - 1] == b':') {
                    continue;
                }
                return Some((&text[..i], &text[i + 1..]));
            }
            _ => {}
        }
    }
    None
}

/// Field names/types of an anonymous record value (`f1`, `f2`, ... with types read from the values).
pub fn record_fields_of(values: &Record, ty: TypeId) -> Option<Vec<(String, TypeId)>> {
    let _ = ty;
    Some(values.iter().enumerate().map(|(i, v)| (format!("f{}", i + 1), TypeId::of(datum_type(v)))).collect())
}

/// A plausible type for a bare datum (anonymous record fields).
pub fn datum_type(v: &Datum) -> Oid {
    match v {
        Datum::Bool(_) => oids::BOOL,
        Datum::Int2(_) => oids::INT2,
        Datum::Int4(_) => oids::INT4,
        Datum::Int8(_) => oids::INT8,
        Datum::Float4(_) => oids::FLOAT4,
        Datum::Float8(_) => oids::FLOAT8,
        Datum::Numeric(_) => oids::NUMERIC,
        Datum::Date(_) => oids::DATE,
        Datum::Timestamp(_) => oids::TIMESTAMP,
        Datum::TimestampTz(_) => oids::TIMESTAMPTZ,
        Datum::Interval(_) => oids::INTERVAL,
        Datum::Jsonb(_) => oids::JSONB,
        Datum::Json(_) => oids::JSON,
        Datum::Bytea(_) => oids::BYTEA,
        Datum::Uuid(_) => oids::UUID,
        Datum::Record(_) => oids::RECORD,
        _ => oids::TEXT,
    }
}

pub fn lookup_in(scopes: &[Scope], name: &str) -> Option<usize> {
    for s in scopes.iter().rev() {
        for (n, idx) in s.names.iter().rev() {
            if n == name {
                return Some(*idx);
            }
        }
    }
    None
}

fn lookup_label<'s>(scopes: &'s [Scope], label: &str) -> Option<&'s Scope> {
    scopes.iter().rev().find(|s| s.label.as_deref() == Some(label))
}

fn in_scope(s: &Scope, name: &str) -> Option<usize> {
    s.names.iter().rev().find(|(n, _)| n == name).map(|(_, i)| *i)
}

fn is_composite_var(v: &Var) -> bool {
    v.is_record() || v.rec_fields.is_some()
}

/// Resolve `a`, `a.b`, `a.b.c` (module docs of [`Interp::resolve`]).
pub fn resolve_parts(scopes: &[Scope], vars: &[Var], parts: &[String]) -> Option<VarRef> {
    match parts {
        [a] => lookup_in(scopes, a).map(VarRef::Var),
        [a, b] => {
            if let Some(s) = lookup_label(scopes, a) {
                if let Some(i) = in_scope(s, b) {
                    return Some(VarRef::Var(i));
                }
            }
            let i = lookup_in(scopes, a)?;
            if vars.get(i).is_some_and(is_composite_var) {
                return Some(VarRef::Field(i, b.clone()));
            }
            None
        }
        [a, b, c] => {
            let s = lookup_label(scopes, a)?;
            let i = in_scope(s, b)?;
            if vars.get(i).is_some_and(is_composite_var) {
                return Some(VarRef::Field(i, c.clone()));
            }
            None
        }
        _ => None,
    }
}

pub fn not_assigned(name: &str) -> PgError {
    PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("record \"{name}\" is not assigned yet"))
        .with_detail("The tuple structure of a not-yet-assigned record is indeterminate.")
}

pub fn no_field(rec: &str, field: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_COLUMN, format!("record \"{rec}\" has no field \"{field}\""))
}

pub fn not_a_variable(text: &str) -> PgError {
    PgError::new(SqlState::SYNTAX_ERROR, format!("\"{text}\" is not a known variable"))
}
