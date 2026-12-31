//! Per-access-method validation rules for [`Validator`].
use super::{bit, bits, coercible, exact, options, Signature, Validator, INTERNAL, MAX_STRATEGY};
use crate::index_am;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::names::format_type;
use pgarbor_types::oids;

impl Validator<'_> {
    pub(super) fn btree(&mut self) -> Result<()> {
        const IN_RANGE: i16 = 3;
        for p in self.procs.clone() {
            let (left, right) = (p.lefttype, p.righttype);
            let want = match p.procnum {
                1 => exact(oids::INT4, &[left, right]),
                IN_RANGE => exact(oids::BOOL, &[left, left, right, oids::BOOL, oids::BOOL]),
                4 => exact(oids::BOOL, &[oids::OID]),
                5 => options(),
                // Sort support and skip support.
                2 | 6 => exact(oids::VOID, &[INTERNAL]),
                _ => {
                    self.check_function(&p, None)?;
                    continue;
                }
            };
            self.check_function(&p, Some(want))?;
        }
        for o in self.operators.clone() {
            self.check_strategy(&o, 5);
            self.check_no_ordering(&o);
            self.check_operator_signature(&o, oids::BOOL)?;
        }
        let groups = self.groups();
        let mut pairs = 0;
        let mut types: Vec<Oid> = Vec::new();
        let mut own = false;
        for g in &groups {
            // The offset type of a RANGE window frame needs no support of its own.
            if g.operators == 0 && g.functions == bit(IN_RANGE) {
                continue;
            }
            pairs += 1;
            own |= g.left == self.class.input_type && g.right == self.class.input_type;
            types.extend([g.left, g.right]);
            if g.operators != bits(1..=5) {
                self.missing_for_types("operator(s)", g.left, g.right)?;
            }
            if g.functions & bit(1) == 0 {
                self.missing_for_types("support function", g.left, g.right)?;
            }
        }
        types.sort_unstable();
        types.dedup();
        if !own {
            self.class_problem("is missing operator(s)".into());
        }
        if pairs != types.len() * types.len() {
            self.family_problem("is missing cross-type operator(s)".into());
        }
        Ok(())
    }

    pub(super) fn hash(&mut self) -> Result<()> {
        let mut hashable: Vec<Oid> = Vec::new();
        for p in self.procs.clone() {
            self.check_same_types(&p);
            let want = match p.procnum {
                1 => Some(exact(oids::INT4, &[p.lefttype])),
                2 => Some(exact(oids::INT8, &[p.lefttype, oids::INT8])),
                3 => Some(options()),
                _ => None,
            };
            if self.check_function(&p, want)? && !hashable.contains(&p.lefttype) {
                hashable.push(p.lefttype);
            }
        }
        for o in self.operators.clone() {
            self.check_strategy(&o, 1);
            self.check_no_ordering(&o);
            self.check_operator_signature(&o, oids::BOOL)?;
            if !hashable.contains(&o.lefttype) || !hashable.contains(&o.righttype) {
                let operator = self.operator(o.operator);
                self.family_problem(format!("lacks support function for operator {operator}"));
            }
        }
        let groups = self.groups();
        for g in &groups {
            if g.operators != bit(1) {
                self.missing_for_types("operator(s)", g.left, g.right)?;
            }
        }
        if self.own_group(&groups).is_none() {
            self.class_problem("is missing operator(s)".into());
        }
        if groups.len() != hashable.len() * hashable.len() {
            self.family_problem("is missing cross-type operator(s)".into());
        }
        Ok(())
    }

    /// Validator for a bloom opclass (PG 18.7 `contrib/bloom/blvalidate.c`).
    pub(super) fn bloom(&mut self) -> Result<()> {
        use pgarbor_types::contrib::bloom::{BLOOM_HASH_PROC, BLOOM_NSTRATEGIES, BLOOM_OPTIONS_PROC};
        let (input, key) = (self.class.input_type, self.key_type());
        for p in self.procs.clone() {
            self.check_same_types(&p);
            if p.lefttype != input {
                continue;
            }
            let want = match p.procnum {
                BLOOM_HASH_PROC => Some(exact(oids::INT4, &[key])),
                BLOOM_OPTIONS_PROC => Some(options()),
                _ => None,
            };
            self.check_function(&p, want)?;
        }
        for o in self.operators.clone() {
            self.check_strategy(&o, BLOOM_NSTRATEGIES);
            self.check_no_ordering(&o);
            self.check_operator_signature(&o, oids::BOOL)?;
        }
        let groups = self.groups();
        let own = self.own_group(&groups).map(|g| g.functions);
        self.check_required(own, &[BLOOM_HASH_PROC]);
        Ok(())
    }

    pub(super) fn pgvector(&mut self, _am: index_am::VectorAm) -> Result<()> {
        let input = self.class.input_type;
        for p in self.procs.clone() {
            self.check_same_types(&p);
            if p.lefttype != input {
                continue;
            }
            let want = match p.procnum {
                1 => Some(exact(oids::FLOAT8, &[input, input])),
                2 => Some(exact(oids::FLOAT8, &[input])),
                3 => Some(exact(oids::INT4, &[input])),
                4 => Some(exact(oids::BOOL, &[input])),
                5 => Some(options()),
                _ => None,
            };
            self.check_function(&p, want)?;
        }
        for o in self.operators.clone() {
            self.check_strategy(&o, 1);
            let result = self.operator_result(&o, "incorrect ORDER BY opfamily specification")?;
            self.check_operator_signature(&o, result)?;
        }
        let groups = self.groups();
        let own = self.own_group(&groups).map(|g| g.functions);
        self.check_required(own, &[1]);
        if self.own_group(&groups).is_none_or(|g| g.operators & bit(1) == 0) {
            self.class_problem("is missing operator(s)".into());
        }
        Ok(())
    }

    pub(super) fn gist(&mut self) -> Result<()> {
        const DISTANCE: i16 = 8;
        const TRANSLATE_STRATEGY: i16 = 12;
        let (input, key) = (self.class.input_type, self.key_type());
        for p in self.procs.clone() {
            self.check_same_types(&p);
            // The stored type is known for the class itself, not for the rest of the family.
            if p.lefttype != input {
                continue;
            }
            let want = match p.procnum {
                1 => coercible(oids::BOOL, 5, &[INTERNAL, input, oids::INT2, oids::OID, INTERNAL]),
                2 => coercible(key, 2, &[INTERNAL, INTERNAL]),
                // Compress, decompress and fetch.
                3 | 4 | 9 => exact(INTERNAL, &[INTERNAL]),
                5 => exact(INTERNAL, &[INTERNAL, INTERNAL, INTERNAL]),
                6 => exact(INTERNAL, &[INTERNAL, INTERNAL]),
                7 => coercible(INTERNAL, 3, &[key, key, INTERNAL]),
                DISTANCE => coercible(oids::FLOAT8, 5, &[INTERNAL, input, oids::INT2, oids::OID, INTERNAL]),
                10 => options(),
                11 => exact(oids::VOID, &[INTERNAL]),
                TRANSLATE_STRATEGY => {
                    // It is registered for "any", whatever the class indexes.
                    let ok = self.has_signature(p.proc, &exact(oids::INT2, &[oids::INT4]))?
                        && p.lefttype == oids::ANY
                        && p.righttype == oids::ANY;
                    if !ok {
                        self.wrong_signature(&p);
                    }
                    continue;
                }
                _ => {
                    self.check_function(&p, None)?;
                    continue;
                }
            };
            self.check_function(&p, Some(want))?;
        }
        for o in self.operators.clone() {
            // A class may use any positive number.
            self.check_strategy(&o, i16::MAX);
            if o.purpose != b's' {
                // PG `gistvalidate`: ordering ops require a distance proc registered on (op.lefttype, op.lefttype).
                let left = o.lefttype;
                let distance = self
                    .procs
                    .iter()
                    .any(|p| p.procnum == DISTANCE && p.lefttype == left && p.righttype == left);
                if !distance {
                    self.invalid_ordering(&o, "unsupported ORDER BY specification");
                }
            }
            let result = self.operator_result(&o, "incorrect ORDER BY opfamily specification")?;
            self.check_operator_signature(&o, result)?;
        }
        let groups = self.groups();
        let own = self.own_group(&groups).map(|g| g.functions);
        self.check_required(own, &[1, 2, 5, 6, 7]);
        Ok(())
    }

    pub(super) fn gin(&mut self) -> Result<()> {
        const CONSISTENT: i16 = 4;
        const TRICONSISTENT: i16 = 6;
        let (input, key) = (self.class.input_type, self.key_type());
        for p in self.procs.clone() {
            self.check_same_types(&p);
            if p.lefttype != input {
                continue;
            }
            // Older classes leave out the last parameters.
            let want = match p.procnum {
                1 => Some(coercible(oids::INT4, 2, &[key, key])),
                2 => Some(coercible(INTERNAL, 2, &[input, INTERNAL, INTERNAL])),
                3 => Some(coercible(
                    INTERNAL,
                    5,
                    &[input, INTERNAL, oids::INT2, INTERNAL, INTERNAL, INTERNAL, INTERNAL],
                )),
                CONSISTENT => Some(coercible(
                    oids::BOOL,
                    6,
                    &[INTERNAL, oids::INT2, input, oids::INT4, INTERNAL, INTERNAL, INTERNAL, INTERNAL],
                )),
                5 => Some(coercible(oids::INT4, 4, &[key, key, oids::INT2, INTERNAL])),
                TRICONSISTENT => Some(coercible(
                    oids::CHAR,
                    7,
                    &[INTERNAL, oids::INT2, input, oids::INT4, INTERNAL, INTERNAL, INTERNAL],
                )),
                7 => Some(options()),
                _ => None,
            };
            self.check_function(&p, want)?;
        }
        for o in self.operators.clone() {
            self.check_strategy(&o, MAX_STRATEGY);
            self.check_no_ordering(&o);
            self.check_operator_signature(&o, oids::BOOL)?;
        }
        let groups = self.groups();
        let own = self.own_group(&groups).map(|g| g.functions);
        self.check_required(own, &[2, 3]);
        if own.is_none_or(|have| have & (bit(CONSISTENT) | bit(TRICONSISTENT)) == 0) {
            self.class_problem(format!("is missing support function {CONSISTENT} or {TRICONSISTENT}"));
        }
        Ok(())
    }

    pub(super) fn spgist(&mut self) -> Result<()> {
        const COMPRESS: i16 = 6;
        let mut groups = self.groups();
        // The pair of types and the leaf type of the config function seen last.
        let mut config: Option<(Oid, Oid, Oid)> = None;
        for p in self.procs.clone() {
            self.check_same_types(&p);
            let want = match p.procnum {
                1 => {
                    let ok = self.has_signature(p.proc, &exact(oids::VOID, &[INTERNAL, INTERNAL]))?;
                    let mut leaf = if self.class.key_type == 0 { p.lefttype } else { self.class.key_type };
                    if ok
                        && let Some(own) = self.config_leaf_type(p.proc)?.filter(|own| *own != leaf) {
                            let (is, declared) = (format_type(self.env, own, -1)?, format_type(self.env, leaf, -1)?);
                            self.report(format!("SP-GiST leaf data type {is} does not match declared type {declared}"));
                            leaf = own;
                        }
                    // Values stored as they are need no compress function.
                    if leaf == p.lefttype {
                        for g in groups.iter_mut().filter(|g| g.left == p.lefttype && g.right == p.righttype) {
                            g.functions |= bit(COMPRESS);
                        }
                    }
                    config = Some((p.lefttype, p.righttype, leaf));
                    if !ok {
                        self.wrong_signature(&p);
                    }
                    continue;
                }
                2..=4 => Some(exact(oids::VOID, &[INTERNAL, INTERNAL])),
                5 => Some(exact(oids::BOOL, &[INTERNAL, INTERNAL])),
                COMPRESS => match config {
                    Some((left, right, leaf)) if left == p.lefttype && right == p.righttype => {
                        Some(exact(leaf, &[p.lefttype]))
                    }
                    _ => {
                        self.wrong_signature(&p);
                        continue;
                    }
                },
                7 => Some(options()),
                _ => None,
            };
            self.check_function(&p, want)?;
        }
        for o in self.operators.clone() {
            self.check_strategy(&o, MAX_STRATEGY);
            let result = self.operator_result(&o, "invalid ORDER BY specification")?;
            self.check_operator_signature(&o, result)?;
        }
        for g in &groups {
            if g.operators == 0 {
                self.missing_for_types("operator(s)", g.left, g.right)?;
            }
            if g.left != g.right {
                continue;
            }
            for number in (1..=COMPRESS).filter(|n| g.functions & bit(*n) == 0) {
                let ty = format_type(self.env, g.left, -1)?;
                self.family_problem(format!("is missing support function {number} for type {ty}"));
            }
        }
        if self.own_group(&groups).is_none() {
            self.class_problem("is missing operator(s)".into());
        }
        Ok(())
    }

    /// The leaf type a config function sets, if it sets one. Only functions of the server can have its
    /// signature.
    fn config_leaf_type(&self, func: Oid) -> Result<Option<Oid>> {
        match self.env.internal_symbol(func) {
            Some("spg_bbox_quad_config") => Ok(Some(oids::BOX)),
            Some(
                "spg_quad_config" | "spg_kd_config" | "spg_text_config" | "spg_box_quad_config" | "spg_range_quad_config"
                | "inet_spg_config",
            ) => Ok(None),
            _ => Err(PgError::unimplemented(
                "CAT-49",
                format!("the SP-GiST config function {}", self.function(func)),
            )),
        }
    }

    pub(super) fn brin(&mut self) -> Result<()> {
        let mut all_functions = 0;
        for p in self.procs.clone() {
            let want = match p.procnum {
                1 => Some(exact(INTERNAL, &[INTERNAL])),
                2 => Some(exact(oids::BOOL, &[INTERNAL, INTERNAL, INTERNAL, INTERNAL])),
                3 => Some(Signature {
                    result: oids::BOOL,
                    exact: true,
                    min_args: 3,
                    args: vec![INTERNAL, INTERNAL, INTERNAL, oids::INT4],
                }),
                4 => Some(exact(oids::BOOL, &[INTERNAL, INTERNAL, INTERNAL])),
                5 => Some(options()),
                // The class alone knows what its additional functions look like.
                11..=15 => {
                    all_functions |= bit(p.procnum);
                    continue;
                }
                _ => None,
            };
            if self.check_function(&p, want)? {
                all_functions |= bit(p.procnum);
            }
        }
        // The strategies in use differ between families. Those between different types may be special.
        let mut all_operators = 0;
        for o in self.operators.clone() {
            if self.check_strategy(&o, MAX_STRATEGY) && o.lefttype == o.righttype {
                all_operators |= bit(o.strategy);
            }
            self.check_no_ordering(&o);
            self.check_operator_signature(&o, oids::BOOL)?;
        }
        let groups = self.groups();
        for g in &groups {
            if g.functions == 0 && g.left != g.right {
                continue;
            }
            if g.operators != all_operators {
                self.missing_for_types("operator(s)", g.left, g.right)?;
            }
            if g.functions != all_functions {
                self.missing_for_types("support function(s)", g.left, g.right)?;
            }
        }
        let own = self.own_group(&groups).map(|g| (g.operators, g.functions));
        if own.is_none_or(|(operators, _)| operators != all_operators) {
            self.class_problem("is missing operator(s)".into());
        }
        self.check_required(own.map(|(_, functions)| functions), &[1, 2, 3, 4]);
        Ok(())
    }
}
