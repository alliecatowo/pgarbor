//! Fast integer hashing and unboxed scalar argument evaluation for [`super`].

use super::*;

/// Fast deterministic hasher for integer hash-table keys (no SipHash overhead).
#[derive(Clone, Copy, Default)]
pub(super) struct FastIntBuildHasher;

pub(super) struct FastIntHasher(u64);

impl BuildHasher for FastIntBuildHasher {
    type Hasher = FastIntHasher;
    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastIntHasher(0)
    }
}

impl Hasher for FastIntHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h = h.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ u64::from(b);
        }
        self.0 = h;
    }
    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.write_u64(i as u64);
    }
    #[inline]
    fn write_u64(&mut self, mut x: u64) {
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        self.0 = x ^ (x >> 31);
    }
}

/// Unboxed binary arithmetic operator supported directly inside [`FastAggSpec`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FastBinOp {
    Add,
    Sub,
    Mul,
}

/// Argument source for [`FastAggSpec`]: either a direct input slot or a strict checked binary
/// arithmetic expression over two input slots with exact PG 18.7 overflow/underflow/NULL semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FastArg {
    Col(usize),
    Int4Op { op: FastBinOp, lhs: usize, rhs: usize },
    Int8Op { op: FastBinOp, lhs: usize, rhs: usize },
    Float8Op { op: FastBinOp, lhs: usize, rhs: usize },
}

impl FastArg {
    pub(super) fn from_expr(expr: &BoundExpr, is_default_acl: &impl Fn(Oid) -> bool) -> Option<Self> {
        match &expr.kind {
            ExprKind::InputRef(slot) => Some(Self::Col(*slot as usize)),
            ExprKind::Op(op) => {
                if op.args.len() != 2
                    || !op.op.strict
                    || op.op.collation != 0
                    || op.op.proc >= crate::eval_call::FIRST_USER_OID
                    || !is_default_acl(op.op.proc)
                {
                    return None;
                }
                let (ExprKind::InputRef(lhs), ExprKind::InputRef(rhs)) = (&op.args[0].kind, &op.args[1].kind) else {
                    return None;
                };
                let (lhs, rhs) = (*lhs as usize, *rhs as usize);
                let l_oid = op.args[0].ty.oid;
                let r_oid = op.args[1].ty.oid;
                let res_oid = expr.ty.oid;
                let prosrc = builtin_proc(op.op.proc)?.prosrc;
                match (prosrc, l_oid, r_oid, res_oid) {
                    ("int4pl", oids::INT4, oids::INT4, oids::INT4) => {
                        Some(Self::Int4Op { op: FastBinOp::Add, lhs, rhs })
                    }
                    ("int4mi", oids::INT4, oids::INT4, oids::INT4) => {
                        Some(Self::Int4Op { op: FastBinOp::Sub, lhs, rhs })
                    }
                    ("int4mul", oids::INT4, oids::INT4, oids::INT4) => {
                        Some(Self::Int4Op { op: FastBinOp::Mul, lhs, rhs })
                    }
                    ("int8pl", oids::INT8, oids::INT8, oids::INT8) => {
                        Some(Self::Int8Op { op: FastBinOp::Add, lhs, rhs })
                    }
                    ("int8mi", oids::INT8, oids::INT8, oids::INT8) => {
                        Some(Self::Int8Op { op: FastBinOp::Sub, lhs, rhs })
                    }
                    ("int8mul", oids::INT8, oids::INT8, oids::INT8) => {
                        Some(Self::Int8Op { op: FastBinOp::Mul, lhs, rhs })
                    }
                    ("float8pl", oids::FLOAT8, oids::FLOAT8, oids::FLOAT8) => {
                        Some(Self::Float8Op { op: FastBinOp::Add, lhs, rhs })
                    }
                    ("float8mi", oids::FLOAT8, oids::FLOAT8, oids::FLOAT8) => {
                        Some(Self::Float8Op { op: FastBinOp::Sub, lhs, rhs })
                    }
                    ("float8mul", oids::FLOAT8, oids::FLOAT8, oids::FLOAT8) => {
                        Some(Self::Float8Op { op: FastBinOp::Mul, lhs, rhs })
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    #[inline]
    pub(super) fn eval_int4(self, row: &[Datum]) -> Result<Option<i32>> {
        match self {
            Self::Col(col) => match row.get(col) {
                Some(Datum::Int4(v)) => Ok(Some(*v)),
                Some(Datum::Null) | None => Ok(None),
                Some(other) => Err(PgError::internal(format!("expected Int4, got {other:?}"))),
            },
            Self::Int4Op { op, lhs, rhs } => {
                let (Some(Datum::Int4(a)), Some(Datum::Int4(b))) = (row.get(lhs), row.get(rhs)) else {
                    return if matches!(row.get(lhs), Some(Datum::Null) | None)
                        || matches!(row.get(rhs), Some(Datum::Null) | None)
                    {
                        Ok(None)
                    } else {
                        Err(PgError::internal("expected Int4 operands for fast aggregate op"))
                    };
                };
                let r = match op {
                    FastBinOp::Add => a.checked_add(*b),
                    FastBinOp::Sub => a.checked_sub(*b),
                    FastBinOp::Mul => a.checked_mul(*b),
                };
                r.map(Some)
                    .ok_or_else(|| PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"))
            }
            _ => Err(PgError::internal("mismatched fast aggregate argument kind (expected Int4)")),
        }
    }

    #[inline]
    pub(super) fn eval_int8(self, row: &[Datum]) -> Result<Option<i64>> {
        match self {
            Self::Col(col) => match row.get(col) {
                Some(Datum::Int8(v)) => Ok(Some(*v)),
                Some(Datum::Null) | None => Ok(None),
                Some(other) => Err(PgError::internal(format!("expected Int8, got {other:?}"))),
            },
            Self::Int8Op { op, lhs, rhs } => {
                let (Some(Datum::Int8(a)), Some(Datum::Int8(b))) = (row.get(lhs), row.get(rhs)) else {
                    return if matches!(row.get(lhs), Some(Datum::Null) | None)
                        || matches!(row.get(rhs), Some(Datum::Null) | None)
                    {
                        Ok(None)
                    } else {
                        Err(PgError::internal("expected Int8 operands for fast aggregate op"))
                    };
                };
                let r = match op {
                    FastBinOp::Add => a.checked_add(*b),
                    FastBinOp::Sub => a.checked_sub(*b),
                    FastBinOp::Mul => a.checked_mul(*b),
                };
                r.map(Some)
                    .ok_or_else(|| PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range"))
            }
            _ => Err(PgError::internal("mismatched fast aggregate argument kind (expected Int8)")),
        }
    }

    #[inline]
    pub(super) fn eval_float8(self, row: &[Datum]) -> Result<Option<f64>> {
        match self {
            Self::Col(col) => match row.get(col) {
                Some(Datum::Float8(v)) => Ok(Some(*v)),
                Some(Datum::Null) | None => Ok(None),
                Some(other) => Err(PgError::internal(format!("expected Float8, got {other:?}"))),
            },
            Self::Float8Op { op, lhs, rhs } => {
                let (Some(Datum::Float8(a)), Some(Datum::Float8(b))) = (row.get(lhs), row.get(rhs)) else {
                    return if matches!(row.get(lhs), Some(Datum::Null) | None)
                        || matches!(row.get(rhs), Some(Datum::Null) | None)
                    {
                        Ok(None)
                    } else {
                        Err(PgError::internal("expected Float8 operands for fast aggregate op"))
                    };
                };
                let (a, b) = (*a, *b);
                let r = match op {
                    FastBinOp::Add => a + b,
                    FastBinOp::Sub => a - b,
                    FastBinOp::Mul => a * b,
                };
                if r.is_infinite() && !a.is_infinite() && !b.is_infinite() {
                    return Err(PgError::new(
                        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                        "value out of range: overflow",
                    ));
                }
                if matches!(op, FastBinOp::Mul) && r == 0.0 && a != 0.0 && b != 0.0 {
                    return Err(PgError::new(
                        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                        "value out of range: underflow",
                    ));
                }
                Ok(Some(r))
            }
            _ => Err(PgError::internal("mismatched fast aggregate argument kind (expected Float8)")),
        }
    }

    #[inline]
    pub(super) fn eval_is_non_null(self, row: &[Datum]) -> Result<bool> {
        match self {
            Self::Col(col) => Ok(row.get(col).is_some_and(|d| !matches!(d, Datum::Null))),
            Self::Int4Op { .. } => Ok(self.eval_int4(row)?.is_some()),
            Self::Int8Op { .. } => Ok(self.eval_int8(row)?.is_some()),
            Self::Float8Op { .. } => Ok(self.eval_float8(row)?.is_some()),
        }
    }
}

pub(super) struct FastIntHashSpec {
    pub(super) key_col: usize,
    pub(super) key_ty_oid: Oid,
    pub(super) aggs: Vec<FastAggSpec>,
}

#[derive(Default)]
pub(super) struct FastIntHashState {
    pub(super) map: HashMap<i64, usize, FastIntBuildHasher>,
    pub(super) null_group: Option<usize>,
    pub(super) keys: Vec<Option<i64>>,
    /// Flat accumulator storage: group `gi` owns `accs[gi * naggs .. (gi + 1) * naggs]`.
    pub(super) accs: Vec<FastAgg>,
    pub(super) active: bool,
}

impl FastIntHashState {
    pub(super) fn clear(&mut self) {
        self.map.clear();
        self.null_group = None;
        self.keys.clear();
        self.accs.clear();
        self.active = false;
    }
}

pub(super) fn int_key_to_datum(oid: Oid, v: Option<i64>) -> Datum {
    match (oid, v) {
        (_, None) => Datum::Null,
        (oids::INT2, Some(k)) => Datum::Int2(k as i16),
        (oids::INT4, Some(k)) => Datum::Int4(k as i32),
        (_, Some(k)) => Datum::Int8(k),
    }
}

pub(super) fn extract_int_key_datum(row: &[Datum], col: usize) -> Result<Option<i64>> {
    match row.get(col) {
        Some(Datum::Null) | None => Ok(None),
        Some(Datum::Int2(v)) => Ok(Some(i64::from(*v))),
        Some(Datum::Int4(v)) => Ok(Some(i64::from(*v))),
        Some(Datum::Int8(v)) => Ok(Some(*v)),
        Some(other) => Err(PgError::internal(format!("expected integer group key, got {other:?}"))),
    }
}
