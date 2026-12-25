//! Bound expressions written as PostgreSQL writes a `pg_node_tree` (`nodes/outfuncs.c`): fields in the
//! order `nodes/primnodes.h` declares them, parse locations left out (-1).
mod datum;

use pgarbor_catalog::model::Relation;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::cast::{CastPlan, CastStep};
use pgarbor_types::{oids, Datum, TypeEnv, TypeId};

use crate::ir::*;

const DEFAULT_COLLATION: Oid = 100;

/// `parse_collate.c`: the collation an expression carries and how strongly.
#[derive(Clone, Copy, Default)]
struct Coll {
    oid: Oid,
    /// 0 none, 1 implicit, 2 conflicting implicit, 3 explicit.
    strength: u8,
}

fn merge(a: Coll, b: Coll) -> Coll {
    if a.strength != b.strength {
        return if a.strength > b.strength { a } else { b };
    }
    if a.strength != 1 || a.oid == b.oid || b.oid == DEFAULT_COLLATION {
        a
    } else if a.oid == DEFAULT_COLLATION {
        b
    } else {
        Coll { oid: 0, strength: 2 }
    }
}

fn unsupported(what: &str) -> PgError {
    PgError::unimplemented("DDL-NODE-TREE", format!("pg_node_tree of {what} is not supported"))
}

/// PG `outToken`.
fn token(s: &str) -> String {
    if s.is_empty() {
        return "\"\"".to_string();
    }
    let mut out = String::new();
    let mut chars = s.chars();
    let (first, second) = (chars.next(), chars.next());
    if matches!(first, Some('<' | '"' | '0'..='9'))
        || (matches!(first, Some('+' | '-')) && matches!(second, Some('0'..='9' | '.')))
    {
        out.push('\\');
    }
    for c in s.chars() {
        if matches!(c, ' ' | '\n' | '\t' | '(' | ')' | '{' | '}' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

pub(crate) fn list(items: &[String]) -> String {
    if items.is_empty() { "<>".to_string() } else { format!("({})", items.join(" ")) }
}

/// `COERCE_EXPLICIT_CALL` 0, `COERCE_EXPLICIT_CAST` 1, `COERCE_IMPLICIT_CAST` 2.
fn form(f: CoercionForm) -> u8 {
    match f {
        CoercionForm::ExplicitCall => 0,
        CoercionForm::Explicit => 1,
        CoercionForm::Implicit => 2,
    }
}

pub(crate) struct TreeWriter<'a> {
    env: &'a CatalogEnv,
    /// The relation behind each range table index, from 1.
    rels: Vec<&'a Relation>,
    /// The one variable is a domain's `VALUE`.
    domain: bool,
    /// What the `CaseTestExpr`s being written stand for.
    case_test: Vec<(TypeId, Coll)>,
}

impl<'a> TreeWriter<'a> {
    pub(crate) fn new(env: &'a CatalogEnv, rels: Vec<&'a Relation>, domain: bool) -> Self {
        TreeWriter { env, rels, domain, case_test: Vec::new() }
    }

    fn type_collation(&self, ty: Oid) -> Oid {
        self.env.type_info(ty).map_or(0, |t| t.collation)
    }

    /// The collation of a node of type `ty` whose inputs carry `inputs`.
    fn result(&self, ty: Oid, inputs: Coll) -> Coll {
        match self.type_collation(ty) {
            0 => Coll::default(),
            _ if inputs.strength > 0 => inputs,
            own => Coll { oid: own, strength: 1 },
        }
    }

    pub(crate) fn expr(&mut self, e: &BoundExpr) -> Result<String> {
        self.node(e).map(|(text, _)| text)
    }

    fn nodes(&mut self, list_of: &[BoundExpr], inputs: &mut Coll) -> Result<Vec<String>> {
        list_of
            .iter()
            .map(|e| {
                let (text, coll) = self.node(e)?;
                *inputs = merge(*inputs, coll);
                Ok(text)
            })
            .collect()
    }

    pub(crate) fn constant(&self, value: &Datum, ty: TypeId, collation: Oid) -> Result<String> {
        let info = self.env.type_info(ty.oid).ok_or_else(|| unsupported("an unknown type"))?;
        let null = matches!(value, Datum::Null);
        let mut image = "<>".to_string();
        if !null {
            let bytes = datum::image(self.env, ty.oid, value).ok_or_else(|| unsupported("a constant of this type"))?;
            image.clear();
            datum::write(&mut image, ty.oid, info.len, info.byval, &bytes);
        }
        Ok(format!(
            "{{CONST :consttype {} :consttypmod {} :constcollid {collation} :constlen {} :constbyval {} \
             :constisnull {null} :location -1 :constvalue {image}}}",
            ty.oid, ty.typmod, info.len, info.byval
        ))
    }

    fn op(&mut self, label: &str, op: &OpRef, ty: Oid, args: &[BoundExpr]) -> Result<(String, Coll)> {
        let mut inputs = Coll::default();
        let written = self.nodes(args, &mut inputs)?;
        let result = self.result(ty, inputs);
        Ok((
            format!(
                "{{{label} :opno {} :opfuncid {} :opresulttype {ty} :opretset false :opcollid {} :inputcollid {} \
                 :args {} :location -1}}",
                op.op,
                op.proc,
                result.oid,
                inputs.oid,
                list(&written)
            ),
            result,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn func(&self, proc: Oid, ty: Oid, set: bool, variadic: bool, form: u8, args: &[String], inputs: Coll) -> (String, Coll) {
        let result = self.result(ty, inputs);
        let text = format!(
            "{{FUNCEXPR :funcid {proc} :funcresulttype {ty} :funcretset {set} :funcvariadic {variadic} \
             :funcformat {form} :funccollid {} :inputcollid {} :args {} :location -1}}",
            result.oid,
            inputs.oid,
            list(args)
        );
        (text, result)
    }

    fn relabel(&self, arg: &str, ty: TypeId, how: u8, inputs: Coll) -> (String, Coll) {
        let result = self.result(ty.oid, inputs);
        let text = format!(
            "{{RELABELTYPE :arg {arg} :resulttype {} :resulttypmod {} :resultcollid {} :relabelformat {how} :location -1}}",
            ty.oid, ty.typmod, result.oid
        );
        (text, result)
    }

    fn array_coerce(&self, arg: &str, each: &str, to: TypeId, how: u8, inputs: Coll) -> (String, Coll) {
        let result = self.result(to.oid, inputs);
        let text = format!(
            "{{ARRAYCOERCEEXPR :arg {arg} :elemexpr {each} :resulttype {} :resulttypmod {} :resultcollid {} \
             :coerceformat {how} :location -1}}",
            to.oid, to.typmod, result.oid
        );
        (text, result)
    }

    fn case_test(&self) -> Result<(String, Coll)> {
        let (ty, coll) = *self.case_test.last().ok_or_else(|| unsupported("a stray CASE value"))?;
        let text =
            format!("{{CASETESTEXPR :typeId {} :typeMod {} :collation {}}}", ty.oid, ty.typmod, coll.oid);
        Ok((text, coll))
    }

    /// PG `coerce_type` / `coerce_type_typmod`: the nodes that carry out `plan` over `arg`.
    fn cast(&mut self, mut text: String, mut coll: Coll, plan: &CastPlan, how: CoercionForm) -> Result<(String, Coll)> {
        let base = match self.env.type_info(plan.to.oid) {
            Some(t) if t.typtype == b'd' => TypeId { oid: t.basetype, typmod: t.typmod },
            _ => plan.to,
        };
        let domain = plan.steps.iter().any(|s| matches!(s, CastStep::DomainCheck { .. }));
        let target = if domain { base } else { plan.to };
        let how_code = form(how);
        let mut from = plan.from;
        for step in &plan.steps {
            (text, coll) = match step {
                // A conversion to the type the value already has leaves no node.
                CastStep::Relabel if from.oid == target.oid => (text, coll),
                CastStep::Relabel => {
                    let element = |oid: Oid| self.env.type_info(oid).filter(|t| t.category == b'A').map_or(0, |t| t.elem);
                    let (old, new) = (element(from.oid), element(target.oid));
                    if old != 0 && new != 0 {
                        // PG relabels the elements of an array one by one.
                        let element = self.result(old, coll);
                        self.case_test.push((TypeId::of(old), element));
                        let each = self.case_test().map(|(t, c)| self.relabel(&t, TypeId::of(new), how_code, c));
                        self.case_test.pop();
                        self.array_coerce(&text, &each?.0, target, how_code, coll)
                    } else {
                        self.relabel(&text, TypeId::of(target.oid), how_code, coll)
                    }
                }
                CastStep::Func { proc, nargs, .. } => {
                    let mut args = vec![text];
                    if *nargs > 1 {
                        args.push(self.constant(&Datum::Int4(target.typmod), TypeId::of(oids::INT4), 0)?);
                    }
                    if *nargs > 2 {
                        let explicit = Datum::Bool(how != CoercionForm::Implicit);
                        args.push(self.constant(&explicit, TypeId::of(oids::BOOL), 0)?);
                    }
                    self.func(*proc, target.oid, false, false, how_code, &args, coll)
                }
                CastStep::ViaIo { to, .. } => {
                    let result = self.result(to.oid, coll);
                    let text = format!(
                        "{{COERCEVIAIO :arg {text} :resulttype {} :resultcollid {} :coerceformat {how_code} :location -1}}",
                        to.oid, result.oid
                    );
                    (text, result)
                }
                CastStep::Typmod { to, explicit } => {
                    // The length coercion functions of `pg_cast` (source and target the same type).
                    let (proc, nargs) = match to.oid {
                        1043 => (669, 3),
                        1042 => (668, 3),
                        1560 => (1685, 3),
                        1562 => (1687, 3),
                        1700 => (1703, 2),
                        1083 => (1968, 2),
                        1114 => (1961, 2),
                        1184 => (1967, 2),
                        1266 => (1969, 2),
                        1186 => (1200, 2),
                        _ => return Err(unsupported("this length coercion")),
                    };
                    let mut args = vec![text];
                    args.push(self.constant(&Datum::Int4(to.typmod), TypeId::of(oids::INT4), 0)?);
                    if nargs > 2 {
                        args.push(self.constant(&Datum::Bool(*explicit), TypeId::of(oids::BOOL), 0)?);
                    }
                    self.func(proc, to.oid, false, false, how_code, &args, coll)
                }
                CastStep::ArrayCoerce { elem_plan } => {
                    let element = self.result(elem_plan.from.oid, coll);
                    self.case_test.push((elem_plan.from, element));
                    let each = self.case_test().and_then(|(t, c)| self.cast(t, c, elem_plan, how));
                    self.case_test.pop();
                    let typed = TypeId { oid: target.oid, typmod: elem_plan.to.typmod };
                    self.array_coerce(&text, &each?.0, typed, how_code, coll)
                }
                CastStep::RecordCoerce { to } => {
                    let written = format!(
                        "{{CONVERTROWTYPEEXPR :arg {text} :resulttype {} :convertformat {how_code} :location -1}}",
                        to.oid
                    );
                    (written, Coll::default())
                }
                CastStep::DomainCheck { domain } => self.to_domain(&text, *domain, plan.to.typmod, how, coll),
            };
            from = target;
        }
        Ok((text, coll))
    }

    fn to_domain(&self, arg: &str, domain: Oid, typmod: i32, how: CoercionForm, inputs: Coll) -> (String, Coll) {
        let result = self.result(domain, inputs);
        let text = format!(
            "{{COERCETODOMAIN :arg {arg} :resulttype {domain} :resulttypmod {typmod} :resultcollid {} \
             :coercionformat {} :location -1}}",
            result.oid,
            form(how)
        );
        (text, result)
    }

    fn node(&mut self, e: &BoundExpr) -> Result<(String, Coll)> {
        let ty = e.ty.oid;
        let mut inputs = Coll::default();
        Ok(match &e.kind {
            ExprKind::Const(value) => {
                let own = self.type_collation(ty);
                let coll = if own == 0 { Coll::default() } else { Coll { oid: own, strength: 1 } };
                (self.constant(value, e.ty, own)?, coll)
            }
            ExprKind::Column(c) if self.domain => {
                let own = self.type_collation(ty);
                let coll = if own == 0 { Coll::default() } else { Coll { oid: own, strength: 1 } };
                let text = format!(
                    "{{COERCETODOMAINVALUE :typeId {ty} :typeMod {} :collation {own} :location -1}}",
                    e.ty.typmod
                );
                let _ = c;
                (text, coll)
            }
            ExprKind::Column(c) => {
                let rel = usize::try_from(c.rt_index).ok().and_then(|i| self.rels.get(i.checked_sub(1)?));
                let column = rel.and_then(|r| r.column(c.attnum));
                let own = match column {
                    Some(column) if column.collation != 0 => column.collation,
                    _ => self.type_collation(ty),
                };
                let coll = if own == 0 { Coll::default() } else { Coll { oid: own, strength: 1 } };
                let (no, att) = (c.rt_index, c.attnum);
                let text = format!(
                    "{{VAR :varno {no} :varattno {att} :vartype {ty} :vartypmod {} :varcollid {own} :varnullingrels (b) \
                     :varlevelsup {} :varreturningtype 0 :varnosyn {no} :varattnosyn {att} :location -1}}",
                    e.ty.typmod, c.levels_up
                );
                (text, coll)
            }
            ExprKind::Op(op) => self.op("OPEXPR", &op.op, ty, &op.args)?,
            ExprKind::DistinctFrom(d) => {
                let args = [d.left.clone(), d.right.clone()];
                let (text, coll) = self.op("DISTINCTEXPR", &d.eq, oids::BOOL, &args)?;
                if d.negated {
                    (format!("{{BOOLEXPR :boolop not :args ({text}) :location -1}}"), coll)
                } else {
                    (text, coll)
                }
            }
            ExprKind::NullIf(n) => {
                let args = [n.left.clone(), n.right.clone()];
                self.op("NULLIFEXPR", &n.eq, ty, &args)?
            }
            ExprKind::Bool(b) => {
                let op = match b.op {
                    BoolOp::And => "and",
                    BoolOp::Or => "or",
                    BoolOp::Not => "not",
                };
                let args = self.nodes(&b.args, &mut inputs)?;
                (format!("{{BOOLEXPR :boolop {op} :args {} :location -1}}", list(&args)), Coll::default())
            }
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
                self.func(f.func, ty, f.retset, f.variadic, how, &args, inputs)
            }
            ExprKind::Cast(c) => {
                let (arg, coll) = self.node(&c.arg)?;
                self.cast(arg, coll, &c.plan, c.form)?
            }
            ExprKind::CoerceToDomain(c) => {
                let (arg, coll) = self.node(&c.arg)?;
                self.to_domain(&arg, c.domain, e.ty.typmod, c.form, coll)
            }
            ExprKind::Collate(c) => {
                let (arg, _) = self.node(&c.arg)?;
                (
                    format!("{{COLLATEEXPR :arg {arg} :collOid {} :location -1}}", c.collation),
                    Coll { oid: c.collation, strength: 3 },
                )
            }
            ExprKind::NullTest(n) => {
                let (arg, _) = self.node(&n.arg)?;
                (
                    format!(
                        "{{NULLTEST :arg {arg} :nulltesttype {} :argisrow {} :location -1}}",
                        u8::from(!n.is_null),
                        n.row_semantics
                    ),
                    Coll::default(),
                )
            }
            ExprKind::BooleanTest(t) => {
                let (arg, _) = self.node(&t.arg)?;
                let test = match t.test {
                    BoolTestKind::IsTrue => 0,
                    BoolTestKind::IsNotTrue => 1,
                    BoolTestKind::IsFalse => 2,
                    BoolTestKind::IsNotFalse => 3,
                    BoolTestKind::IsUnknown => 4,
                    BoolTestKind::IsNotUnknown => 5,
                };
                (format!("{{BOOLEANTEST :arg {arg} :booltesttype {test} :location -1}}"), Coll::default())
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
            ExprKind::CaseTestValue => self.case_test()?,
            ExprKind::Coalesce(args) => {
                let args = self.nodes(args, &mut inputs)?;
                let result = self.result(ty, inputs);
                (
                    format!(
                        "{{COALESCEEXPR :coalescetype {ty} :coalescecollid {} :args {} :location -1}}",
                        result.oid,
                        list(&args)
                    ),
                    result,
                )
            }
            ExprKind::MinMax(m) => {
                let args = self.nodes(&m.args, &mut inputs)?;
                let result = self.result(ty, inputs);
                (
                    format!(
                        "{{MINMAXEXPR :minmaxtype {ty} :minmaxcollid {} :inputcollid {} :op {} :args {} :location -1}}",
                        result.oid,
                        inputs.oid,
                        u8::from(!m.greatest),
                        list(&args)
                    ),
                    result,
                )
            }
            ExprKind::Array(a) => {
                let elements = self.nodes(&a.elements, &mut inputs)?;
                let result = self.result(ty, inputs);
                (
                    format!(
                        "{{ARRAYEXPR :array_typeid {ty} :array_collid {} :element_typeid {} :elements {} \
                         :multidims {} :list_start -1 :list_end -1 :location -1}}",
                        result.oid,
                        a.elem_type,
                        list(&elements),
                        a.multidims
                    ),
                    result,
                )
            }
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
            ExprKind::FieldSelect(f) => {
                let (arg, _) = self.node(&f.arg)?;
                let own = self.type_collation(ty);
                let coll = if own == 0 { Coll::default() } else { Coll { oid: own, strength: 1 } };
                (
                    format!(
                        "{{FIELDSELECT :arg {arg} :fieldnum {} :resulttype {ty} :resulttypmod {} :resultcollid {own}}}",
                        f.field, e.ty.typmod
                    ),
                    coll,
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

#[cfg(test)]
mod tests {
    use super::token;

    #[test]
    fn out_token_matches_pg_quoting() {
        assert_eq!(token(""), "\"\"");
        assert_eq!(token("\"a"), "\\\"a");
        assert_eq!(token("<x"), "\\<x");
        assert_eq!(token("1a"), "\\1a");
        assert_eq!(token("-1"), "\\-1");
        assert_eq!(token("+.5"), "\\+.5");
        assert_eq!(token("a b(c){d}\\e\n\t"), "a\\ b\\(c\\)\\{d\\}\\\\e\\\n\\\t");
        assert_eq!(token("plain_name"), "plain_name");
    }
}
