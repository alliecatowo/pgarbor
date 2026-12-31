//! Money/float sum & avg, min/max, bool, bit, and `any_value` aggregate states (split from `basic.rs`).

use super::{one_arg, AggState};
use crate::compare::cmp_datums;
use crate::context::FuncCtx;
use crate::datum::{type_mismatch, Datum, TypeId};
use pgarbor_common::{PgError, Result, SqlState};
use std::cmp::Ordering;

fn float_overflow() -> PgError {
    PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow")
}

// ---------------------------------------------------------------------------------------------
// sum over float4 / float8 (IEEE accumulation; first input copied as PG's NULL start state)
// ---------------------------------------------------------------------------------------------

pub(super) struct MoneySum {
    pub(super) sum: Option<i64>,
}

impl AggState for MoneySum {
    fn partial(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
    fn combine(&mut self, other: &dyn std::any::Any, ctx: &FuncCtx) -> Result<()> {
        let other = super::super::same::<Self>(other)?;
        if let Some(sum) = other.sum {
            self.transition(&[Datum::Int8(sum)], ctx)?;
        }
        Ok(())
    }
    fn transition(&mut self, args: &[Datum], _ctx: &FuncCtx) -> Result<()> {
        let v = match one_arg("sum", args)? {
            Datum::Null => return Ok(()),
            Datum::Int8(v) => *v,
            other => return Err(type_mismatch("money", other)),
        };
        self.sum = Some(self.sum.unwrap_or(0).checked_add(v).ok_or_else(|| {
            PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "money out of range")
        })?);
        Ok(())
    }
    fn finalize(&self, _ctx: &FuncCtx) -> Result<Datum> {
        Ok(self.sum.map_or(Datum::Null, Datum::Int8))
    }
}

pub(super) struct Float4Sum {
    pub(super) sum: Option<f32>,
}

impl AggState for Float4Sum {
    fn partial(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
    fn combine(&mut self, other: &dyn std::any::Any, ctx: &FuncCtx) -> Result<()> {
        let other = super::super::same::<Self>(other)?;
        if let Some(sum) = other.sum {
            self.transition(&[Datum::Float4(sum)], ctx)?;
        }
        Ok(())
    }
    fn transition(&mut self, args: &[Datum], _ctx: &FuncCtx) -> Result<()> {
        let a = one_arg("sum", args)?;
        let v = match a {
            Datum::Null => return Ok(()),
            Datum::Float4(v) => *v,
            other => return Err(type_mismatch("Float4", other)),
        };
        self.sum = Some(match self.sum {
            None => v,
            Some(s) => {
                let r = s + v;
                if r.is_infinite() && !s.is_infinite() && !v.is_infinite() {
                    return Err(float_overflow());
                }
                r
            }
        });
        Ok(())
    }
    fn finalize(&self, _ctx: &FuncCtx) -> Result<Datum> {
        Ok(match self.sum {
            None => Datum::Null,
            Some(s) => Datum::Float4(s),
        })
    }
}

pub(super) struct Float8Sum {
    pub(super) sum: Option<f64>,
}

impl AggState for Float8Sum {
    fn partial(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
    fn combine(&mut self, other: &dyn std::any::Any, ctx: &FuncCtx) -> Result<()> {
        let other = super::super::same::<Self>(other)?;
        if let Some(sum) = other.sum {
            self.transition(&[Datum::Float8(sum)], ctx)?;
        }
        Ok(())
    }
    fn transition(&mut self, args: &[Datum], _ctx: &FuncCtx) -> Result<()> {
        let a = one_arg("sum", args)?;
        let v = match a {
            Datum::Null => return Ok(()),
            Datum::Float8(v) => *v,
            other => return Err(type_mismatch("Float8", other)),
        };
        self.sum = Some(match self.sum {
            None => v,
            Some(s) => {
                let r = s + v;
                if r.is_infinite() && !s.is_infinite() && !v.is_infinite() {
                    return Err(float_overflow());
                }
                r
            }
        });
        Ok(())
    }
    fn finalize(&self, _ctx: &FuncCtx) -> Result<Datum> {
        Ok(match self.sum {
            None => Datum::Null,
            Some(s) => Datum::Float8(s),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// avg over float4 / float8 (float8_accum, Youngs-Cramer; result float8)
// ---------------------------------------------------------------------------------------------

pub(super) struct FloatAvg {
    /// PG's `N` (count of non-NULL inputs).
    pub(super) n: i64,
    /// PG's `Sx`.
    pub(super) sx: f64,
    /// PG's `Sxx`, kept only for its overflow check.
    pub(super) sxx: f64,
}

impl AggState for FloatAvg {
    fn partial(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
    fn combine(&mut self, other: &dyn std::any::Any, _ctx: &FuncCtx) -> Result<()> {
        let other = super::super::same::<Self>(other)?;
        if other.n == 0 {
            return Ok(());
        }
        if self.n == 0 {
            (self.n, self.sx, self.sxx) = (other.n, other.sx, other.sxx);
            return Ok(());
        }
        let (n1, n2) = (self.n as f64, other.n as f64);
        let sx = self.sx + other.sx;
        if sx.is_infinite() && !self.sx.is_infinite() && !other.sx.is_infinite() {
            return Err(float_overflow());
        }
        let tmp = self.sx / n1 - other.sx / n2;
        self.sxx += other.sxx + n1 * n2 * tmp * tmp / (n1 + n2);
        self.n += other.n;
        self.sx = sx;
        Ok(())
    }
    fn transition(&mut self, args: &[Datum], _ctx: &FuncCtx) -> Result<()> {
        let a = one_arg("avg", args)?;
        let v = match a {
            Datum::Null => return Ok(()),
            Datum::Float4(x) => *x as f64,
            Datum::Float8(x) => *x,
            other => return Err(type_mismatch("Float4|Float8", other)),
        };
        let prev_n = self.n as f64;
        let n = prev_n + 1.0;
        let sx = self.sx + v;
        let mut sxx = self.sxx;
        if self.n > 0 {
            let tmp = v * n - sx;
            let denom = n * prev_n;
            sxx += tmp * tmp / denom;
            if sx.is_infinite() || sxx.is_infinite() {
                if !self.sx.is_infinite() && !v.is_infinite() {
                    return Err(float_overflow());
                }
                sxx = f64::NAN;
            }
        } else if v.is_nan() || v.is_infinite() {
            sxx = f64::NAN;
        }
        self.n += 1;
        self.sx = sx;
        self.sxx = sxx;
        Ok(())
    }
    fn finalize(&self, _ctx: &FuncCtx) -> Result<Datum> {
        if self.n == 0 {
            return Ok(Datum::Null);
        }
        Ok(Datum::Float8(self.sx / self.n as f64))
    }
}

// ---------------------------------------------------------------------------------------------
// min / max (any type with cmp_datums ordering; ties take the newer value like PG's larger/smaller)
// ---------------------------------------------------------------------------------------------

pub(super) struct MinMax {
    pub(super) ty: TypeId,
    pub(super) is_max: bool,
    pub(super) cur: Option<Datum>,
}

impl AggState for MinMax {
    fn partial(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
    fn combine(&mut self, other: &dyn std::any::Any, ctx: &FuncCtx) -> Result<()> {
        let other = super::super::same::<Self>(other)?;
        if let Some(value) = &other.cur {
            self.transition(std::slice::from_ref(value), ctx)?;
        }
        Ok(())
    }
    fn transition(&mut self, args: &[Datum], ctx: &FuncCtx) -> Result<()> {
        let a = one_arg(if self.is_max { "max" } else { "min" }, args)?;
        if a.is_null() {
            return Ok(());
        }
        let replace = match self.cur.as_ref() {
            None => true,
            Some(c) => {
                let ord = cmp_datums(ctx.env, self.ty, c, a)?;
                // PG: max keeps the state only when state > new; min only when state < new.
                if self.is_max {
                    ord != Ordering::Greater
                } else {
                    ord != Ordering::Less
                }
            }
        };
        if replace {
            self.cur = Some(a.clone());
        }
        Ok(())
    }
    fn finalize(&self, _ctx: &FuncCtx) -> Result<Datum> {
        Ok(self.cur.clone().unwrap_or(Datum::Null))
    }
}

// ---------------------------------------------------------------------------------------------
// bool_and / bool_or (counts, so retract is exact)
// ---------------------------------------------------------------------------------------------

pub(super) struct BoolAgg {
    pub(super) is_and: bool,
    pub(super) n: i64,
    pub(super) t: i64,
    pub(super) f: i64,
}

impl BoolAgg {
    fn apply(&mut self, args: &[Datum], sign: i64) -> Result<()> {
        let a = one_arg(if self.is_and { "bool_and" } else { "bool_or" }, args)?;
        match a {
            Datum::Null => {}
            Datum::Bool(b) => {
                self.n += sign;
                if *b {
                    self.t += sign;
                } else {
                    self.f += sign;
                }
            }
            other => return Err(type_mismatch("Bool", other)),
        }
        Ok(())
    }
}

impl AggState for BoolAgg {
    fn partial(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
    fn combine(&mut self, other: &dyn std::any::Any, _ctx: &FuncCtx) -> Result<()> {
        let other = super::super::same::<Self>(other)?;
        self.n += other.n;
        self.t += other.t;
        self.f += other.f;
        Ok(())
    }
    fn transition(&mut self, args: &[Datum], _ctx: &FuncCtx) -> Result<()> {
        self.apply(args, 1)
    }
    fn retract(&mut self, args: &[Datum], _ctx: &FuncCtx) -> Result<bool> {
        self.apply(args, -1)?;
        Ok(true)
    }
    fn finalize(&self, _ctx: &FuncCtx) -> Result<Datum> {
        if self.n == 0 {
            return Ok(Datum::Null);
        }
        Ok(Datum::Bool(if self.is_and { self.f == 0 } else { self.t > 0 }))
    }
}

// ---------------------------------------------------------------------------------------------
// bit_and / bit_or / bit_xor over int2 / int4 / int8
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub(super) enum BitOp {
    And,
    Or,
    Xor,
}

#[derive(Clone, Copy)]
pub(super) enum BitWidth {
    I16,
    I32,
    I64,
}

pub(super) struct BitAgg {
    pub(super) op: BitOp,
    pub(super) width: BitWidth,
    /// Running value, sign-extended. Bitwise ops commute with sign extension, so narrowing at the end is exact.
    pub(super) cur: Option<i64>,
}

impl AggState for BitAgg {
    fn partial(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
    fn combine(&mut self, other: &dyn std::any::Any, _ctx: &FuncCtx) -> Result<()> {
        let other = super::super::same::<Self>(other)?;
        if let Some(v) = other.cur {
            self.cur = Some(match self.cur {
                None => v,
                Some(c) => match self.op {
                    BitOp::And => c & v,
                    BitOp::Or => c | v,
                    BitOp::Xor => c ^ v,
                },
            });
        }
        Ok(())
    }
    fn transition(&mut self, args: &[Datum], _ctx: &FuncCtx) -> Result<()> {
        let a = one_arg("bit_and", args)?;
        let v: i64 = match a {
            Datum::Null => return Ok(()),
            Datum::Int2(x) => *x as i64,
            Datum::Int4(x) => *x as i64,
            Datum::Int8(x) => *x,
            other => return Err(type_mismatch("Int2|Int4|Int8", other)),
        };
        self.cur = Some(match self.cur {
            None => v,
            Some(c) => match self.op {
                BitOp::And => c & v,
                BitOp::Or => c | v,
                BitOp::Xor => c ^ v,
            },
        });
        Ok(())
    }
    fn finalize(&self, _ctx: &FuncCtx) -> Result<Datum> {
        Ok(match self.cur {
            None => Datum::Null,
            Some(c) => match self.width {
                BitWidth::I16 => Datum::Int2(c as i16),
                BitWidth::I32 => Datum::Int4(c as i32),
                BitWidth::I64 => Datum::Int8(c),
            },
        })
    }
}

/// `bit_and(bit)` / `bit_or(bit)` / `bit_xor(bit)`: bitwise combination of equal-length bit strings
/// (the operators `&`, `|`, `#`); NULL inputs are skipped, no input gives NULL.
pub(super) struct BitStringAgg {
    pub(super) op: BitOp,
    pub(super) cur: Option<Datum>,
}

impl AggState for BitStringAgg {
    fn partial(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
    fn combine(&mut self, other: &dyn std::any::Any, ctx: &FuncCtx) -> Result<()> {
        match &super::super::same::<Self>(other)?.cur {
            Some(v) => self.transition(std::slice::from_ref(v), ctx),
            None => Ok(()),
        }
    }
    fn transition(&mut self, args: &[Datum], _ctx: &FuncCtx) -> Result<()> {
        let a = one_arg("bit_and", args)?;
        if a.is_null() {
            return Ok(());
        }
        self.cur = Some(match self.cur.take() {
            None => a.clone(),
            Some(c) => match self.op {
                BitOp::And => crate::extra_types::bit_combine(&[c, a.clone()], "AND", |x, y| x & y)?,
                BitOp::Or => crate::extra_types::bit_combine(&[c, a.clone()], "OR", |x, y| x | y)?,
                BitOp::Xor => crate::extra_types::bit_combine(&[c, a.clone()], "XOR", |x, y| x ^ y)?,
            },
        });
        Ok(())
    }
    fn finalize(&self, _ctx: &FuncCtx) -> Result<Datum> {
        Ok(self.cur.clone().unwrap_or(Datum::Null))
    }
}

// ---------------------------------------------------------------------------------------------
// any_value
// ---------------------------------------------------------------------------------------------

pub(super) struct AnyValue {
    pub(super) cur: Option<Datum>,
}

impl AggState for AnyValue {
    fn transition(&mut self, args: &[Datum], _ctx: &FuncCtx) -> Result<()> {
        let a = one_arg("any_value", args)?;
        if self.cur.is_none() && !a.is_null() {
            self.cur = Some(a.clone());
        }
        Ok(())
    }
    fn finalize(&self, _ctx: &FuncCtx) -> Result<Datum> {
        Ok(self.cur.clone().unwrap_or(Datum::Null))
    }
}
