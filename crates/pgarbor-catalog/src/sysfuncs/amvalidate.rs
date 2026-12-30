//! `amvalidate(oid)`: is an operator class, with the family it belongs to, complete and well formed?
//!
//! Each index access method has rules of its own, as its handler has in PostgreSQL. A broken rule is
//! reported as an INFO message (42P17) and makes the result false; the check then goes on, so one call
//! reports everything. A user access method follows the rules of the handler it names, and its
//! messages name that handler's method.
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::cast::lookup::is_binary_coercible;
use pgarbor_types::catalog_data::builtin_proc;
use pgarbor_types::context::RegKind;
use pgarbor_types::names::format_type;
use pgarbor_types::{oids, TypeEnv};

use super::CatalogCallCtx;
use crate::env::CatalogEnv;
use crate::errors;
use crate::ext::OpClassInfo;
use crate::index_am;
use crate::model::ext::{AmOpEntry, AmProcEntry};
use crate::model::IndexMethod;

const INTERNAL: Oid = oids::INTERNAL;
/// Highest strategy number of the methods that leave the meaning of strategies to the class.
const MAX_STRATEGY: i16 = 63;

/// The operators and support functions of a family for one pair of input types, as sets of numbers.
struct Group {
    left: Oid,
    right: Oid,
    operators: u64,
    functions: u64,
}

/// `1 << number`, or nothing for a number the sets have no room for.
fn bit(number: i16) -> u64 {
    if (1..=MAX_STRATEGY).contains(&number) { 1u64 << number } else { 0 }
}

fn bits(numbers: std::ops::RangeInclusive<i16>) -> u64 {
    numbers.map(bit).fold(0, |set, b| set | b)
}

/// What a support function must look like. With `exact`, its parameters have exactly the types
/// `args`; otherwise values of these types must be binary coercible to them. Only the first
/// `min_args` parameters are required.
struct Signature {
    result: Oid,
    exact: bool,
    min_args: usize,
    args: Vec<Oid>,
}

fn exact(result: Oid, args: &[Oid]) -> Signature {
    Signature { result, exact: true, min_args: args.len(), args: args.to_vec() }
}

fn coercible(result: Oid, min_args: usize, args: &[Oid]) -> Signature {
    Signature { result, exact: false, min_args, args: args.to_vec() }
}

/// The options function of an operator class, the same for every access method.
fn options() -> Signature {
    exact(oids::VOID, &[INTERNAL])
}

#[derive(Clone, Copy)]
enum AmKind {
    Core(IndexMethod),
    Bloom,
}

struct Validator<'a> {
    env: &'a CatalogEnv,
    am: AmKind,
    vector_am: Option<index_am::VectorAm>,
    class: OpClassInfo,
    family_name: String,
    operators: Vec<AmOpEntry>,
    procs: Vec<AmProcEntry>,
    problems: Vec<PgError>,
}

/// `amvalidate(opclass)`: the result, after a message for every problem.
pub(super) fn amvalidate(ctx: &CatalogCallCtx, opclass: Oid) -> Result<bool> {
    let env = ctx.env;
    let class = env.opclass_info(opclass).ok_or_else(|| errors::cache_lookup_failed("operator class", opclass))?;
    let vector_am = index_am::vector_am_of(env, class.method);
    let am = if index_am::is_bloom_am(env, class.method) {
        AmKind::Bloom
    } else if let Some(m) = index_am::method_of(env, class.method) {
        AmKind::Core(m)
    } else {
        return Err(PgError::internal(format!(
            "function amvalidate is not defined for index access method {}",
            class.method
        )));
    };
    let family =
        env.opfamily_info(class.family).ok_or_else(|| errors::cache_lookup_failed("operator family", class.family))?;
    let mut operators = env.family_operators(class.family);
    operators.sort_by_key(|o| (o.lefttype, o.righttype, o.strategy));
    let mut procs = env.family_procs(class.family);
    procs.sort_by_key(|p| (p.lefttype, p.righttype, p.procnum));
    let mut v = Validator {
        env,
        am,
        vector_am,
        class,
        family_name: family.name,
        operators,
        procs,
        problems: Vec::new(),
    };
    let checked = match vector_am {
        Some(vam) => v.pgvector(vam),
        None => match am {
            AmKind::Bloom => v.bloom(),
            AmKind::Core(IndexMethod::Btree) => v.btree(),
            AmKind::Core(IndexMethod::Hash) => v.hash(),
            AmKind::Core(IndexMethod::Gist) => v.gist(),
            AmKind::Core(IndexMethod::Gin) => v.gin(),
            AmKind::Core(IndexMethod::SpGist) => v.spgist(),
            AmKind::Core(IndexMethod::Brin) => v.brin(),
        },
    };
    let valid = v.problems.is_empty();
    // An error stops the check after the messages of what it found so far.
    for problem in v.problems {
        ctx.session.notice(problem);
    }
    checked.map(|()| valid)
}

impl Validator<'_> {
    // ------------------------------------------------------------------------------- messages

    fn report(&mut self, message: String) {
        self.problems.push(
            PgError::new(SqlState::INVALID_OBJECT_DEFINITION, message)
                .with_severity(pgarbor_common::Severity::Info),
        );
    }

    fn am_name(&self) -> &'static str {
        if let Some(vam) = self.vector_am {
            return vam.name();
        }
        match self.am {
            AmKind::Core(m) => m.name(),
            AmKind::Bloom => "bloom",
        }
    }

    fn family_problem(&mut self, what: String) {
        let message = match self.am {
            AmKind::Bloom => format!("bloom opfamily {} {what}", self.family_name),
            AmKind::Core(_) => format!("operator family \"{}\" of access method {} {what}", self.family_name, self.am_name()),
        };
        self.report(message);
    }

    fn class_problem(&mut self, what: String) {
        let message = match self.am {
            AmKind::Bloom => format!("bloom opclass {} {what}", self.class.name),
            AmKind::Core(_) => format!("operator class \"{}\" of access method {} {what}", self.class.name, self.am_name()),
        };
        self.report(message);
    }

    fn function(&self, oid: Oid) -> String {
        self.env.reg_name(RegKind::Procedure, oid).unwrap_or_else(|| oid.to_string())
    }

    fn operator(&self, oid: Oid) -> String {
        self.env.format_operator(oid).unwrap_or_else(|| oid.to_string())
    }

    fn missing_for_types(&mut self, what: &str, left: Oid, right: Oid) -> Result<()> {
        let (left, right) = (format_type(self.env, left, -1)?, format_type(self.env, right, -1)?);
        self.family_problem(format!("is missing {what} for types {left} and {right}"));
        Ok(())
    }

    // ------------------------------------------------------------------------- shared checks

    /// The pairs of input types the family has members for, by type OID.
    fn groups(&self) -> Vec<Group> {
        let mut groups = std::collections::BTreeMap::<(Oid, Oid), (u64, u64)>::new();
        for o in &self.operators {
            groups.entry((o.lefttype, o.righttype)).or_default().0 |= bit(o.strategy);
        }
        for p in &self.procs {
            groups.entry((p.lefttype, p.righttype)).or_default().1 |= bit(p.procnum);
        }
        groups
            .into_iter()
            .map(|((left, right), (operators, functions))| Group { left, right, operators, functions })
            .collect()
    }

    /// The support functions registered for exactly the input type of the class; `None` when the
    /// family has no member at all for it.
    fn own_group<'g>(&self, groups: &'g [Group]) -> Option<&'g Group> {
        groups.iter().find(|g| g.left == self.class.input_type && g.right == self.class.input_type)
    }

    /// The type the index stores.
    fn key_type(&self) -> Oid {
        if self.class.key_type == 0 { self.class.input_type } else { self.class.key_type }
    }

    fn has_signature(&self, func: Oid, want: &Signature) -> Result<bool> {
        let (args, result, returns_set) = match builtin_proc(func) {
            Some(p) => (p.arg_types.to_vec(), p.ret, p.retset),
            None => {
                let f = self
                    .env
                    .snapshot()
                    .function(func)
                    .ok_or_else(|| errors::cache_lookup_failed("function", func))?;
                (f.in_arg_types(), f.ret, f.retset)
            }
        };
        if result != want.result || returns_set || args.len() < want.min_args || args.len() > want.args.len() {
            return Ok(false);
        }
        for (have, given) in args.iter().zip(&want.args) {
            let fits = if want.exact { have == given } else { is_binary_coercible(self.env, *given, *have)? };
            if !fits {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Checks one support function. `want` is `None` for a number the access method does not have:
    /// the result is then false, and the caller skips its other checks of the function.
    fn check_function(&mut self, p: &AmProcEntry, want: Option<Signature>) -> Result<bool> {
        let ok = match &want {
            Some(want) => self.has_signature(p.proc, want)?,
            None => {
                let function = self.function(p.proc);
                self.family_problem(format!("contains function {function} with invalid support number {}", p.procnum));
                return Ok(false);
            }
        };
        if !ok {
            self.wrong_signature(p);
        }
        Ok(true)
    }

    fn wrong_signature(&mut self, p: &AmProcEntry) {
        let function = self.function(p.proc);
        self.family_problem(format!("contains function {function} with wrong signature for support number {}", p.procnum));
    }

    /// Methods without cross-type support functions register them with twice the same type.
    fn check_same_types(&mut self, p: &AmProcEntry) {
        if p.lefttype != p.righttype {
            let function = self.function(p.proc);
            let msg = match self.am {
                AmKind::Bloom => format!("contains support procedure {function} with cross-type registration"),
                AmKind::Core(_) => format!("contains support function {function} with different left and right input types"),
            };
            self.family_problem(msg);
        }
    }

    /// The strategy number of an operator is from 1 to `max`.
    fn check_strategy(&mut self, o: &AmOpEntry, max: i16) -> bool {
        let ok = o.strategy >= 1 && o.strategy <= max;
        if !ok {
            let operator = self.operator(o.operator);
            self.family_problem(format!("contains operator {operator} with invalid strategy number {}", o.strategy));
        }
        ok
    }

    fn check_no_ordering(&mut self, o: &AmOpEntry) {
        if o.purpose != b's' || o.sortfamily != 0 {
            self.invalid_ordering(o, "invalid ORDER BY specification");
        }
    }

    fn invalid_ordering(&mut self, o: &AmOpEntry, what: &str) {
        let operator = self.operator(o.operator);
        self.family_problem(format!("contains {what} for operator {operator}"));
    }

    /// The operator takes the types it is registered for and returns `result`.
    fn check_operator_signature(&mut self, o: &AmOpEntry, result: Oid) -> Result<()> {
        let info = self.operator_info(o.operator)?;
        if info.result != result || info.kind != b'b' || info.left != o.lefttype || info.right != o.righttype {
            let operator = self.operator(o.operator);
            self.family_problem(format!("contains operator {operator} with wrong signature"));
        }
        Ok(())
    }

    fn operator_info(&self, oid: Oid) -> Result<crate::ext::OperInfo> {
        self.env.operator_info(oid).ok_or_else(|| errors::cache_lookup_failed("operator", oid))
    }

    /// The result type an operator must have: that of the operator itself when it orders rows, which
    /// a btree family must be able to sort.
    fn operator_result(&mut self, o: &AmOpEntry, complaint: &str) -> Result<Oid> {
        if o.purpose == b's' {
            return Ok(oids::BOOL);
        }
        let result = self.operator_info(o.operator)?.result;
        let btree = IndexMethod::Btree.am_oid();
        let sortable = self
            .env
            .all_opclasses()
            .iter()
            .any(|c| c.method == btree && c.family == o.sortfamily && c.input_type == result);
        if !sortable {
            self.invalid_ordering(o, complaint);
        }
        Ok(result)
    }

    /// Complains about each support function in `required` that the class does not have.
    fn check_required(&mut self, own: Option<u64>, required: &[i16]) {
        for number in required {
            if own.is_none_or(|have| have & bit(*number) == 0) {
                self.class_problem(format!("is missing support function {number}"));
            }
        }
    }

    // ----------------------------------------------------------------------- access methods

    fn btree(&mut self) -> Result<()> {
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

    fn hash(&mut self) -> Result<()> {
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
    fn bloom(&mut self) -> Result<()> {
        const BLOOM_HASH_PROC: i16 = 1;
        const BLOOM_OPTIONS_PROC: i16 = 2;
        const BLOOM_NSTRATEGIES: i16 = 1;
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

    fn pgvector(&mut self, _am: index_am::VectorAm) -> Result<()> {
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

    fn gist(&mut self) -> Result<()> {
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
                let distance = self
                    .procs
                    .iter()
                    .any(|p| p.lefttype == o.lefttype && p.righttype == o.lefttype && p.procnum == DISTANCE);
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

    fn gin(&mut self) -> Result<()> {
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

    fn spgist(&mut self) -> Result<()> {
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

    fn brin(&mut self) -> Result<()> {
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

#[cfg(test)]
#[path = "amvalidate_tests.rs"]
mod tests;
