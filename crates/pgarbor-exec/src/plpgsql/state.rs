//! Interpreter state: variables, scopes, name resolution and assignment (PG `pl_comp.c` namespaces,
//! `exec_assign_value`, `exec_move_row`).
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::plpgsql::{PlOptions, VarConflict};
use pgarbor_types::{oids, Datum, TypeId};

use crate::context::ExecContext;
use crate::plfunc;
use crate::record_check::RowLayout;

#[path = "state_assign.rs"]
mod state_assign;
#[path = "state_helpers.rs"]
mod state_helpers;
pub use state_helpers::{
    datum_type, field_of, lookup_in, no_field, not_a_variable, not_assigned, record_fields_of,
    resolve_parts,
};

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
    pub(crate) layout: Option<RowLayout>,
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
        let interp = Interp {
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
}
