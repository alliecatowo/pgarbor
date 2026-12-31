use super::*;

impl<'a> RelEstimate<'a> {
    /// `clauselist_selectivity`: functional dependencies first, then the two ends of a range together, then
    /// every other condition as if independent.
    pub fn conjunction(&self, quals: &[BoundExpr]) -> f64 {
        let rewritten: Vec<BoundExpr> = quals.iter().map(|q| self.with_expressions(q)).collect();
        let mut flat = Vec::new();
        flatten(&rewritten, &mut flat);
        let mut used = vec![false; flat.len()];
        let mut sel = 1.0;
        // A single condition is estimated alone (`clauselist_selectivity`).
        if flat.len() > 1 && self.uses_objects() {
            sel *= self.mcv_and(&flat, &mut used);
            sel *= self.dependencies(&flat, &mut used);
        }
        (sel * self.independent(&flat, &mut used)).clamp(0.0, 1.0)
    }

    /// The conditions not `used` yet, without extended statistics over them together.
    pub(super) fn independent(&self, flat: &[&BoundExpr], used: &mut [bool]) -> f64 {
        let mut sel = 1.0;
        let ends: Vec<Option<(i16, bool, f64, bool)>> = flat.iter().map(|q| self.range_end(q)).collect();
        for i in 0..flat.len() {
            let Some((attnum, ..)) = ends[i].filter(|_| !used[i]) else { continue };
            // Of several bounds on one side only the most selective counts.
            let mut sides: [Option<(f64, bool)>; 2] = [None, None];
            for j in i..flat.len() {
                let Some((_, lower, share, known)) = ends[j].filter(|(a, ..)| !used[j] && *a == attnum) else { continue };
                used[j] = true;
                let side = &mut sides[usize::from(lower)];
                if side.is_none_or(|(best, _)| share < best) {
                    *side = Some((share, known));
                }
            }
            sel *= match sides {
                [Some((high, known)), Some((low, also_known))] if known && also_known => {
                    let nulls = self.column(attnum).map_or(0.0, |c| f64::from(c.null_frac));
                    match low + high - 1.0 + nulls {
                        s if s > 0.0 => s,
                        // Contradictory ends select next to nothing; a clearly negative sum is a bad estimate.
                        s if s < -0.01 => DEFAULT_RANGE_INEQ_SEL,
                        _ => 1.0e-10,
                    }
                }
                [Some(_), Some(_)] => DEFAULT_RANGE_INEQ_SEL,
                [Some((one, _)), None] | [None, Some((one, _))] => one,
                [None, None] => 1.0,
            };
        }
        for (q, used) in flat.iter().zip(used.iter()) {
            if !used {
                sel *= self.clause(q);
            }
        }
        sel.clamp(0.0, 1.0)
    }

    pub(super) fn clause(&self, e: &BoundExpr) -> f64 {
        if let Some(operator) = crate::planner_support::as_operator(self.env, e) {
            return self.clause(&operator);
        }
        let sel = match &e.kind {
            ExprKind::Bool(b) => match (b.op, b.args.as_slice()) {
                (BoolOp::And, args) => self.conjunction(args),
                (BoolOp::Or, args) => self.disjunction(args),
                (BoolOp::Not, [a]) => 1.0 - self.clause(a),
                (BoolOp::Not, _) => cost::sel_of(e),
            },
            ExprKind::NullTest(t) => match &strip_relabel(&t.arg).kind {
                ExprKind::Column(c) => match self.column(c.attnum) {
                    Some(s) if t.is_null => f64::from(s.null_frac),
                    Some(s) => 1.0 - f64::from(s.null_frac),
                    None => cost::sel_of(e),
                },
                _ => cost::sel_of(e),
            },
            ExprKind::ScalarArrayOp(s) => self.element_of_column(s).or_else(|| self.array_selectivity(s)).unwrap_or_else(|| cost::sel_of(e)),
            // `V` is `V = true` (`boolvarsel`).
            ExprKind::Column(c) => match self.column(c.attnum) {
                Some(_) => self.equal(c.attnum, Some(&Datum::Bool(true))),
                None => cost::sel_of(e),
            },
            ExprKind::BooleanTest(t) => match &strip_relabel(&t.arg).kind {
                ExprKind::Column(c) => match self.column(c.attnum) {
                    Some(s) => self.boolean_test(t.test, s),
                    None => cost::sel_of(e),
                },
                _ => cost::boolean_test(t.test, self.clause(&t.arg)),
            },
            // By the first column alone (`rowcomparesel`).
            ExprKind::RowCompare(r) => match (r.ops.first(), r.left.first(), r.right.first()) {
                (Some(op), Some(l), Some(r)) => {
                    let first = OpExpr { op: op.clone(), args: vec![l.clone(), r.clone()] };
                    self.clause(&BoundExpr::new(ExprKind::Op(Box::new(first)), e.ty))
                }
                _ => cost::sel_of(e),
            },
            _ => match self.contained(e) {
                Some(sel) => sel,
                None => self.comparison(e),
            },
        };
        sel.clamp(0.0, 1.0)
    }

    /// `scalararraysel` of a column compared with the elements of an array.
    fn array_selectivity(&self, s: &ScalarArrayOp) -> Option<f64> {
        let column = match &strip_relabel(&s.left).kind {
            ExprKind::Column(c) => Some(c.attnum),
            _ => None,
        };
        let (op, fixed) = match access::estimator(self.env, &s.op) {
            access::Estimator::Comparison(name) => (comparison_name(name), None),
            access::Estimator::Fixed(share) => ("", Some(share)),
        };
        if fixed.is_none() && !matches!(op, "=" | "<>" | "<" | "<=" | ">" | ">=") {
            return None;
        }
        let sorted = access::follows_histogram(self.env, s.op.op);
        let elements: Vec<Option<&Datum>> = match &s.right.kind {
            ExprKind::Array(a) => a.elements.iter().map(|v| self.value(v)).collect(),
            _ => match self.value(&s.right) {
                Some(Datum::Array(a)) => a.items.iter().map(Some).collect(),
                _ => Vec::new(),
            },
        };
        let each = |value: Option<&Datum>| {
            // The operators are strict: no row passes a comparison with a null element.
            if value.is_some_and(Datum::is_null) {
                return 0.0;
            }
            if let Some(share) = fixed {
                return share;
            }
            let Some(attnum) = column else {
                return match op {
                    "=" => DEFAULT_EQ_SEL,
                    "<>" => 1.0 - DEFAULT_EQ_SEL,
                    _ => DEFAULT_INEQ_SEL,
                };
            };
            let open = self.may_call(attnum, s.op.proc);
            let equal = || if open { self.equal(attnum, value) } else { 1.0 / self.distinct(attnum) };
            match op {
                "=" => equal(),
                "<>" => 1.0 - equal() - self.column(attnum).map_or(0.0, |x| f64::from(x.null_frac)),
                _ => match value {
                    Some(v) if v.is_null() => 0.0,
                    Some(v) => {
                        let v = BoundExpr::constant(v.clone(), pgarbor_types::TypeId::UNKNOWN);
                        let test = ColumnTest { sorted, attnum, proc: s.op.proc, op, value: &v };
                        self.ordered(&test).unwrap_or(DEFAULT_INEQ_SEL)
                    }
                    None => DEFAULT_INEQ_SEL,
                },
            }
        };
        let shares: Vec<f64> = if elements.is_empty() {
            if matches!(self.value(&s.right), Some(Datum::Array(_) | Datum::Null)) {
                Vec::new()
            } else {
                vec![each(None); UNKNOWN_ARRAY_LENGTH as usize]
            }
        } else {
            elements.into_iter().map(each).collect()
        };
        let (mut sel, mut disjoint) = if s.use_or { (0.0, 0.0) } else { (1.0, 1.0) };
        for share in shares {
            if s.use_or {
                sel = sel + share - sel * share;
                disjoint += share;
            } else {
                sel *= share;
                disjoint += share - 1.0;
            }
        }
        // Equalities with distinct constants cannot both hold, so their shares add up.
        let exclusive = if s.use_or { op == "=" } else { op == "<>" };
        Some(if exclusive && (0.0..=1.0).contains(&disjoint) { disjoint } else { sel })
    }

    /// Selectivity of a test of a boolean column (`booltestsel`).
    fn boolean_test(&self, test: BoolTestKind, stats: &ColumnStats) -> f64 {
        let unknown = f64::from(stats.null_frac);
        let most = stats.slot(KIND_MCV).and_then(|s| s.values.first().zip(s.numbers.first()));
        let is_true = match most {
            Some((Datum::Bool(true), share)) => f64::from(*share),
            Some((_, share)) => 1.0 - f64::from(*share) - unknown,
            None => (1.0 - unknown) / 2.0,
        };
        match test {
            BoolTestKind::IsUnknown => unknown,
            BoolTestKind::IsNotUnknown => 1.0 - unknown,
            BoolTestKind::IsTrue => is_true,
            BoolTestKind::IsNotTrue => 1.0 - is_true,
            BoolTestKind::IsFalse => 1.0 - is_true - unknown,
            BoolTestKind::IsNotFalse => is_true + unknown,
        }
    }

    /// Selectivity of `column @> array` and `column && array` by the frequency of the elements (`arraycontsel`).
    fn contained(&self, e: &BoundExpr) -> Option<f64> {
        let ExprKind::Op(o) = &e.kind else { return None };
        let [l, r] = o.args.as_slice() else { return None };
        let (l, r) = (strip_relabel(l), strip_relabel(r));
        let (column, value, all) = match (&l.kind, &r.kind, o.op.name.as_str()) {
            (ExprKind::Column(c), _, "@>") => (c, r, true),
            (_, ExprKind::Column(c), "<@") => (c, l, true),
            (ExprKind::Column(c), _, "&&") => (c, r, false),
            (_, ExprKind::Column(c), "&&") => (c, l, false),
            _ => return None,
        };
        let elements: Vec<&Datum> = match (&value.kind, self.value(value)) {
            (_, Some(Datum::Array(a))) => a.items.iter().collect(),
            (ExprKind::Array(a), _) => a.elements.iter().map(|v| self.value(v)).collect::<Option<_>>()?,
            _ => return None,
        };
        if all && elements.iter().any(|v| v.is_null()) {
            return Some(0.0);
        }
        let stats = self.column(column.attnum);
        let frequency = |v: &Datum| self.element_frequency(column.attnum, v);
        let mut distinct: Vec<&Datum> = Vec::new();
        for v in elements.into_iter().filter(|v| !v.is_null()) {
            if !distinct.contains(&v) {
                distinct.push(v);
            }
        }
        let sel = if all {
            distinct.into_iter().map(frequency).product::<f64>()
        } else {
            1.0 - distinct.into_iter().map(|v| 1.0 - frequency(v)).product::<f64>()
        };
        Some(sel * (1.0 - stats.map_or(0.0, |s| f64::from(s.null_frac))))
    }

    /// The share of the arrays of a column that hold `v`, by the frequencies of their elements.
    fn element_frequency(&self, attnum: i16, v: &Datum) -> f64 {
        let known = self.column(attnum).and_then(|s| s.slot(KIND_MCELEM));
        // The list of frequencies ends with the least and the greatest of them.
        let least = known.and_then(|s| s.numbers.get(s.values.len())).map(|f| f64::from(*f));
        let at = known.and_then(|s| s.values.iter().position(|k| order(k, v) == Some(Ordering::Equal)).and_then(|i| s.numbers.get(i)));
        at.map_or(least.map_or(DEFAULT_CONTAIN_SEL, |f| (f / 2.0).min(DEFAULT_CONTAIN_SEL)), |f| f64::from(*f))
    }

    /// `scalararraysel_containment`: `value = ANY (column)` passes the arrays that hold the value, and
    /// `value <> ALL (column)` the others.
    fn element_of_column(&self, s: &ScalarArrayOp) -> Option<f64> {
        let ExprKind::Column(c) = &strip_relabel(&s.right).kind else { return None };
        let value = self.value(&s.left)?;
        if !matches!((s.use_or, s.op.name.as_str()), (true, "=") | (false, "<>")) {
            return None;
        }
        if value.is_null() {
            return Some(0.0);
        }
        let not_null = 1.0 - self.column(c.attnum).map_or(0.0, |x| f64::from(x.null_frac));
        let held = self.element_frequency(c.attnum, value) * not_null;
        Some(if s.use_or { held } else { 1.0 - held })
    }

    fn comparison(&self, e: &BoundExpr) -> f64 {
        let Some(t) = column_test(self.env, e) else {
            if let Some(sel) = self.pattern_selectivity(e) {
                return sel;
            }
            // Not a column against a value: a user's estimator then has its default to give.
            return match &e.kind {
                ExprKind::Op(o) if o.op.op >= pgarbor_common::FIRST_NORMAL_OID && o.args.len() == 2 => {
                    match access::estimator(self.env, &o.op) {
                        access::Estimator::Fixed(share) => share,
                        access::Estimator::Comparison("=") => DEFAULT_EQ_SEL,
                        access::Estimator::Comparison("<>") => 1.0 - DEFAULT_EQ_SEL,
                        access::Estimator::Comparison("<" | "<=" | ">" | ">=") => DEFAULT_INEQ_SEL,
                        access::Estimator::Comparison(_) => cost::sel_of(e),
                    }
                }
                _ => cost::sel_of(e),
            };
        };
        let open = self.may_call(t.attnum, t.proc);
        match t.op {
            "=" if open => self.equal(t.attnum, self.value(t.value)),
            "=" => 1.0 / self.distinct(t.attnum),
            "<>" => {
                let nulls = self.column(t.attnum).map_or(0.0, |c| f64::from(c.null_frac));
                let equal = if open { self.equal(t.attnum, self.value(t.value)) } else { 1.0 / self.distinct(t.attnum) };
                1.0 - equal - nulls
            }
            _ => self.ordered(&t).unwrap_or(DEFAULT_INEQ_SEL),
        }
    }

    /// Selectivity of built-in regex (`~`, `!~`, `~*`, `!~*`) and LIKE (`~~`, `!~~`, `~~*`, `!~~*`)
    /// operators against a constant pattern (PG `like_support.c` `patternsel` / `regex_selectivity` /
    /// `like_selectivity`). Uses column MCV/histogram only when `may_call` grants stats access.
    fn pattern_selectivity(&self, e: &BoundExpr) -> Option<f64> {
        let ExprKind::Op(o) = &e.kind else { return None };
        if o.op.op >= pgarbor_common::FIRST_NORMAL_OID || o.op.collation == pgarbor_types::oids::INDETERMINATE_COLLATION {
            return None;
        }
        let [l, r] = o.args.as_slice() else { return None };
        let ExprKind::Column(c) = &strip_relabel(l).kind else { return None };
        let (is_regex, negated) = match o.op.name.as_str() {
            "~" | "~*" => (true, false),
            "!~" | "!~*" => (true, true),
            "~~" | "~~*" => (false, false),
            "!~~" | "!~~*" => (false, true),
            _ => return None,
        };
        let patt_datum = self.value(r)?;
        if patt_datum.is_null() {
            return Some(0.0);
        }
        let patt = patt_datum.as_str()?;
        let fallback = || {
            let base = if is_regex {
                regex_selectivity(patt.as_bytes(), 0)
            } else {
                like_selectivity(patt.as_bytes())
            };
            if negated { (1.0 - base).clamp(0.0, 1.0) } else { base }
        };
        if !self.may_call(c.attnum, o.op.proc) {
            return Some(fallback());
        }
        let Some(stats) = self.column(c.attnum) else {
            return Some(fallback());
        };
        let Ok(handle) = func::implementation(o.op.proc) else {
            return Some(fallback());
        };
        let io = IoConfig::default();
        let session = TestSession::default();
        let arg_types = [strip_relabel(l).ty, strip_relabel(r).ty];
        let fc = FuncCtx { env: self.env, io: &io, session: &session, arg_types: &arg_types, result_type: TypeId::BOOL, collation: o.op.collation };
        let eval_match = |val: &Datum| -> Option<bool> {
            let res = with_collation(fc.env, o.op.collation, |env| {
                handle.call(&[val.clone(), patt_datum.clone()], &FuncCtx { env, ..fc })
            }).ok()?;
            match res {
                Datum::Bool(b) => Some(b),
                _ => None,
            }
        };
        let null_frac = f64::from(stats.null_frac);
        let (mut common, mut matching) = (0.0, 0.0);
        if let Some(mcv) = stats.slot(KIND_MCV) {
            for (v, f) in mcv.values.iter().zip(&mcv.numbers) {
                let f = f64::from(*f);
                common += f;
                if eval_match(v)? {
                    matching += f;
                }
            }
        }
        let rest = (1.0 - null_frac - common).max(0.0);
        let rest_sel = match stats.slot(KIND_HISTOGRAM) {
            Some(h) if h.values.len() > 1 => {
                let mut hits = 0usize;
                let mut evaluated = true;
                for v in &h.values {
                    match eval_match(v) {
                        Some(true) => hits += 1,
                        Some(false) => {}
                        None => {
                            evaluated = false;
                            break;
                        }
                    }
                }
                if evaluated {
                    hits as f64 / h.values.len() as f64
                } else {
                    let base = if is_regex {
                        regex_selectivity(patt.as_bytes(), 0)
                    } else {
                        like_selectivity(patt.as_bytes())
                    };
                    if negated { (1.0 - base).clamp(0.0, 1.0) } else { base }
                }
            }
            _ => {
                let base = if is_regex {
                    regex_selectivity(patt.as_bytes(), 0)
                } else {
                    like_selectivity(patt.as_bytes())
                };
                if negated { (1.0 - base).clamp(0.0, 1.0) } else { base }
            }
        };
        Some((matching + rest * rest_sel).clamp(0.0, 1.0))
    }

    /// Whether `proc` may be shown values from the statistics of `attnum`.
    pub(super) fn may_call(&self, attnum: i16, proc: Oid) -> bool {
        crate::qual_order::function_leakproof(self.env, proc) || access::readable(self.env, &self.readers, self.table, attnum)
    }

    /// The value of a constant or of a parameter known at planning time.
    pub(super) fn value<'v>(&'v self, e: &'v BoundExpr) -> Option<&'v Datum> {
        match &strip_relabel(e).kind {
            ExprKind::Const(d) => Some(d),
            ExprKind::Param(n) => self.params?.get(usize::try_from(*n).ok()?.checked_sub(1)?),
            _ => None,
        }
    }

    /// `get_variable_numdistinct`.
    pub(crate) fn distinct(&self, attnum: i16) -> f64 {
        let whole = self.tuples.max(1.0);
        if self.is_unique(attnum) {
            return whole;
        }
        match self.column(attnum).map(|c| f64::from(c.distinct)) {
            Some(n) if n > 0.0 => n.min(whole),
            Some(n) if n < 0.0 => (-n * whole).round().max(1.0),
            _ if self.is_bool(attnum) => whole.min(2.0),
            _ => whole.min(DEFAULT_DISTINCT),
        }
    }

    fn is_bool(&self, attnum: i16) -> bool {
        let rel = self.env.snapshot().relation(self.table);
        rel.is_some_and(|r| r.columns.iter().any(|c| c.attnum == attnum && c.type_id == pgarbor_types::TypeId::BOOL))
    }

    /// Number of distinct values, unless it would only be the default for a column nobody counted.
    pub fn known_distinct(&self, attnum: i16) -> Option<f64> {
        let known = self.is_unique(attnum) || self.column(attnum).is_some_and(|c| c.distinct != 0.0);
        known.then(|| self.distinct(attnum))
    }

    pub(crate) fn is_unique(&self, attnum: i16) -> bool {
        attnum == CTID_ATTNUM || crate::system_index::indexes_of(self.env, self.table).iter().any(|i| {
            i.unique && i.predicate.is_none() && matches!(i.key_columns(), [k] if k.column == Some(attnum))
        })
    }

    /// Selectivity of `column = value` (`var_eq_const`, `var_eq_non_const` when the value is not known).
    pub(super) fn equal(&self, attnum: i16, value: Option<&Datum>) -> f64 {
        if value.is_some_and(Datum::is_null) {
            return 0.0;
        }
        let distinct = self.distinct(attnum);
        let Some(stats) = self.column(attnum).filter(|_| !self.is_unique(attnum)) else { return 1.0 / distinct };
        let present = 1.0 - f64::from(stats.null_frac);
        let mcv = stats.slot(KIND_MCV);
        let most = mcv.and_then(|s| s.numbers.first()).map(|f| f64::from(*f));
        let Some(value) = value else {
            return (present / distinct).min(most.unwrap_or(1.0));
        };
        let Some(mcv) = mcv else { return present / distinct };
        if let Some(i) = mcv.values.iter().position(|v| order(v, value) == Some(Ordering::Equal)) {
            return mcv.numbers.get(i).map_or(0.0, |f| f64::from(*f));
        }
        let common: f64 = mcv.numbers.iter().map(|f| f64::from(*f)).sum();
        let others = (distinct - mcv.numbers.len() as f64).max(1.0);
        let least = mcv.numbers.last().map_or(1.0, |f| f64::from(*f));
        let non_mcv = (present - common).max(0.0) / others;
        // Avoid f32 MCV-frequency rounding pushing a uniform non-MCV estimate just below
        // `present / distinct` (e.g., 100 entries of 10/1700 rounded up in f32 on prtx2_2).
        let avg = present / distinct;
        let eps = 0.5 * f64::from(f32::EPSILON) * common / others;
        let non_mcv = if non_mcv < avg && avg - non_mcv <= eps { avg } else { non_mcv };
        non_mcv.min(least)
    }
}
