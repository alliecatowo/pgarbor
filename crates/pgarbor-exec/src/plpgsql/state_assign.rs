//! Variable, field, and subscript assignment methods on [`Interp`] (PG `exec_assign_value`,
//! `exec_move_row`).

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::plpgsql::PlTarget;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::{anon_record, oids, Datum, TypeId};

use super::state_helpers::split_slice;
use super::{
    field_of, no_field, not_a_variable, not_assigned, record_fields_of, Interp, VarRef,
};
use crate::context::ExecContext;
use crate::plfunc;
use crate::record_check::RowLayout;

impl Interp {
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
        // PG 18.7 `exec_move_row_from_datum`: assigning a datum with the exact same stamped type and
        // version already retained in `var` reuses the retained descriptor (so `heap_datum_check`
        // passes and deforming waits until read, e.g. at RAISE). Assigning an outdated datum into an
        // unassigned variable or one with a different retained version checks immediately.
        let same_as_retained = matches!(
            (var.retained, in_stamp),
            (Some((old_oid, old_natts, old_ver)), Some((in_oid, in_natts, in_ver)))
                if old_oid == in_oid && old_natts == in_natts && old_ver == in_ver && var_base == old_oid
        );
        let _ = from_base;
        if of_row && same_as_retained
            && let Datum::Record(r) = &value {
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
        let mut value = crate::record_check::readable(cx, from.oid, value)?;
        if let (Some((old_oid, old_natts, old_ver)), Some((in_oid, _, in_ver))) = (var.retained, in_stamp)
            && old_oid == in_oid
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
                    pgarbor_types::context::CompositeMismatch::Error => return Err(err),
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
                subs.push((lo, hi, true));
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
