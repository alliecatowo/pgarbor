//! Helpers for writing complex `BoundExpr` variants as PostgreSQL `pg_node_tree` nodes.

use pgarbor_common::Result;
use pgarbor_types::{oids, Datum, TypeEnv};

use super::{list, merge, token, unsupported, Coll, FuncNode, TreeWriter};
use crate::ir::*;

impl<'a> TreeWriter<'a> {
    pub(super) fn node_func_or_case(&mut self, e: &BoundExpr) -> Result<(String, Coll)> {
        let ty = e.ty.oid;
        let mut inputs = Coll::default();
        Ok(match &e.kind {
            ExprKind::FuncCall(f) => {
                if f.packed_arg || f.identity_next {
                    return Err(unsupported("this function call"));
                }
                let how = if f.sql_normalize || f.sql_extract || f.sql_at_time_zone || f.sql_at_local || f.func == 3162 {
                    3
                } else if f.is_cast_call {
                    1
                } else {
                    0
                };
                let mut args = self.nodes(&f.args, &mut inputs)?;
                if let Some(written) = &f.written_args {
                    let (positional, named) = written.as_ref();
                    let mut ordered: Vec<String> = args.iter().take(*positional).cloned().collect();
                    for (parameter, name) in named {
                        let arg = args.get(*parameter).ok_or_else(|| unsupported("this named argument"))?;
                        ordered.push(format!(
                            "{{NAMEDARGEXPR :arg {arg} :name {} :argnumber {parameter} :location -1}}",
                            token(name)
                        ));
                    }
                    args = ordered;
                }
                self.func(FuncNode { proc: f.func, ty, set: f.retset, variadic: f.variadic, form: how }, &args, inputs)
            }
            ExprKind::Case(c) => {
                let mut head = "<>".to_string();
                if let Some(arg) = &c.arg {
                    let (text, coll) = self.node(arg)?;
                    head = text;
                    self.case_test.push((arg.ty, coll));
                }
                let mut arms = Vec::new();
                for arm in &c.arms {
                    let cond = self.expr(&arm.cond)?;
                    let (value, coll) = self.node(&arm.result)?;
                    inputs = merge(inputs, coll);
                    arms.push(format!("{{CASEWHEN :expr {cond} :result {value} :location -1}}"));
                }
                if c.arg.is_some() {
                    self.case_test.pop();
                }
                let otherwise = match &c.default {
                    Some(d) => {
                        let (value, coll) = self.node(d)?;
                        inputs = merge(inputs, coll);
                        value
                    }
                    None => self.constant(&Datum::Null, e.ty, self.type_collation(ty))?,
                };
                let result = self.result(ty, inputs);
                (
                    format!(
                        "{{CASEEXPR :casetype {ty} :casecollid {} :arg {head} :args {} :defresult {otherwise} :location -1}}",
                        result.oid,
                        list(&arms)
                    ),
                    result,
                )
            }
            _ => return Err(unsupported("this expression")),
        })
    }

    pub(super) fn node_composite_or_json(&mut self, e: &BoundExpr) -> Result<(String, Coll)> {
        let ty = e.ty.oid;
        let mut inputs = Coll::default();
        Ok(match &e.kind {
            ExprKind::Row(r) => {
                let args = self.nodes(&r.args, &mut inputs)?;
                let anonymous = ty == oids::RECORD;
                let how = if r.explicit_cast { 1 } else { 2 };
                let names: Vec<String> = match anonymous {
                    true => (0..args.len())
                        .map(|i| {
                            let name = r.names.get(i).cloned().unwrap_or_else(|| format!("f{}", i + 1));
                            format!("\"{}\"", if name.is_empty() { String::new() } else { token(&name) })
                        })
                        .collect(),
                    false => Vec::new(),
                };
                (
                    format!(
                        "{{ROWEXPR :args {} :row_typeid {ty} :row_format {how} :colnames {} :location -1}}",
                        list(&args),
                        list(&names)
                    ),
                    Coll::default(),
                )
            }
            ExprKind::Subscript(s) => {
                let (array, coll) = self.node(&s.array)?;
                let element = self.env.type_info(s.array.ty.oid).map_or(0, |t| t.elem);
                let (mut upper, mut lower) = (Vec::new(), Vec::new());
                for item in &s.subscripts {
                    let bound = |w: &mut Self, b: &Option<BoundExpr>| match b {
                        Some(b) => w.expr(b),
                        None => Ok("<>".to_string()),
                    };
                    // A single subscript is PostgreSQL's upper index, whichever side holds it here.
                    if s.is_slice {
                        upper.push(bound(self, &item.upper)?);
                        lower.push(bound(self, &item.lower)?);
                    } else {
                        let index = if item.upper.is_some() { &item.upper } else { &item.lower };
                        upper.push(bound(self, index)?);
                    }
                }
                let result = self.result(ty, coll);
                (
                    format!(
                        "{{SUBSCRIPTINGREF :refcontainertype {} :refelemtype {element} :refrestype {ty} :reftypmod {} \
                         :refcollid {} :refupperindexpr {} :reflowerindexpr {} :refexpr {array} :refassgnexpr <>}}",
                        s.array.ty.oid,
                        e.ty.typmod,
                        result.oid,
                        list(&upper),
                        list(&lower)
                    ),
                    result,
                )
            }
            ExprKind::ScalarArrayOp(s) => {
                let args = [s.left.clone(), s.right.clone()];
                let args = self.nodes(&args, &mut inputs)?;
                (
                    format!(
                        "{{SCALARARRAYOPEXPR :opno {} :opfuncid {} :hashfuncid 0 :negfuncid 0 :useOr {} :inputcollid {} \
                         :args {} :location -1}}",
                        s.op.op,
                        s.op.proc,
                        s.use_or,
                        inputs.oid,
                        list(&args)
                    ),
                    Coll::default(),
                )
            }
            ExprKind::SqlValue(op) => {
                let precise = u8::from(e.ty.typmod >= 0);
                let code = match op {
                    SqlValueOp::CurrentDate => 0,
                    SqlValueOp::CurrentTime => 1 + precise,
                    SqlValueOp::CurrentTimestamp => 3 + precise,
                    SqlValueOp::LocalTime => 5 + precise,
                    SqlValueOp::LocalTimestamp => 7 + precise,
                    SqlValueOp::CurrentRole => 9,
                    SqlValueOp::CurrentUser => 10,
                    SqlValueOp::User => 11,
                    SqlValueOp::SessionUser => 12,
                    SqlValueOp::CurrentCatalog => 13,
                    SqlValueOp::CurrentSchema => 14,
                    SqlValueOp::LostColumn { .. } => return Err(unsupported("a lost column")),
                };
                let own = self.type_collation(ty);
                let coll = if own == 0 { Coll::default() } else { Coll { oid: own, strength: 1 } };
                (
                    format!("{{SQLVALUEFUNCTION :op {code} :type {ty} :typmod {} :location -1}}", e.ty.typmod),
                    coll,
                )
            }
            ExprKind::IsJson(j) => {
                let (arg, _) = self.node(&j.arg)?;
                let kind = match j.kind {
                    IsJsonKind::Value => 0,
                    IsJsonKind::Object => 1,
                    IsJsonKind::Array => 2,
                    IsJsonKind::Scalar => 3,
                };
                let text = format!(
                    "{{JSONISPREDICATE :expr {arg} :format <> :item_type {kind} :unique_keys {} :location -1}}",
                    j.unique_keys
                );
                match j.negated {
                    true => (format!("{{BOOLEXPR :boolop not :args ({text}) :location -1}}"), Coll::default()),
                    false => (text, Coll::default()),
                }
            }
            ExprKind::JsonCtor(j) => {
                let kind = match j.kind {
                    JsonCtorKind::Object => 1,
                    JsonCtorKind::Array => 2,
                    _ => return Err(unsupported("this JSON constructor")),
                };
                let args = self.nodes(&j.args, &mut inputs)?;
                let format = if ty == oids::JSONB { 2 } else { 1 };
                let result = self.result(ty, Coll::default());
                (
                    format!(
                        "{{JSONCONSTRUCTOREXPR :type {kind} :args {} :func <> :coercion <> :returning {{JSONRETURNING \
                         :format {{JSONFORMAT :format_type {format} :encoding 0 :location -1}} :typid {ty} :typmod {}}} \
                         :absent_on_null {} :unique {} :location -1}}",
                        list(&args),
                        e.ty.typmod,
                        j.absent_on_null,
                        j.unique_keys
                    ),
                    result,
                )
            }
            _ => return Err(unsupported("this expression")),
        })
    }
}
