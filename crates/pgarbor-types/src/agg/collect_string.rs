//! `string_agg` (text and bytea) collecting aggregate states, split from [`super`].
use super::{arg, unexpected};
use super::super::AggState;
use crate::context::FuncCtx;
use crate::datum::Datum;
use pgarbor_common::Result;

enum StringAggBuf {
    Plain(String),
    /// Run-length encoded `(delim, value, count)` pairs for large repeated delimiters/values so
    /// exceeding `MaxAllocSize` fails without allocating a gigabyte.
    Runs { len: usize, parts: Vec<(String, String, usize)> },
}

impl StringAggBuf {
    fn len(&self) -> usize {
        match self {
            StringAggBuf::Plain(s) => s.len(),
            StringAggBuf::Runs { len, .. } => *len,
        }
    }

    fn push_pair(&mut self, delim: &str, value: &str) {
        match self {
            StringAggBuf::Plain(s) => {
                if delim.len() >= 1024 || value.len() >= 1024 {
                    let prev = std::mem::take(s);
                    let len = prev.len() + delim.len() + value.len();
                    let parts = vec![
                        (String::new(), prev, 1),
                        (delim.to_string(), value.to_string(), 1),
                    ];
                    *self = StringAggBuf::Runs { len, parts };
                } else {
                    s.push_str(delim);
                    s.push_str(value);
                }
            }
            StringAggBuf::Runs { len, parts } => {
                *len += delim.len() + value.len();
                if let Some((last_d, last_v, count)) = parts.last_mut()
                    && last_d == delim && last_v == value {
                        *count += 1;
                        return;
                    }
                parts.push((delim.to_string(), value.to_string(), 1));
            }
        }
    }

    fn append_buf(&mut self, leading_delim: &str, other: &StringAggBuf) {
        match (self, other) {
            (StringAggBuf::Plain(s), StringAggBuf::Plain(os)) => {
                s.push_str(leading_delim);
                s.push_str(os);
            }
            (this, other) => {
                let parts = match this {
                    StringAggBuf::Plain(s) => {
                        let prev = std::mem::take(s);
                        let len = prev.len();
                        *this = StringAggBuf::Runs { len, parts: vec![(String::new(), prev, 1)] };
                        if let StringAggBuf::Runs { parts, .. } = this { parts } else { return }
                    }
                    StringAggBuf::Runs { parts, .. } => parts,
                };
                let added = leading_delim.len() + other.len();
                match other {
                    StringAggBuf::Plain(os) => {
                        parts.push((leading_delim.to_string(), os.clone(), 1));
                    }
                    StringAggBuf::Runs { parts: other_parts, .. } => {
                        for (idx, (d, v, c)) in other_parts.iter().enumerate() {
                            if idx == 0 {
                                parts.push((leading_delim.to_string(), v.clone(), 1));
                                if *c > 1 {
                                    parts.push((d.clone(), v.clone(), c - 1));
                                }
                            } else {
                                parts.push((d.clone(), v.clone(), *c));
                            }
                        }
                    }
                }
                if let StringAggBuf::Runs { len, .. } = this {
                    *len += added;
                }
            }
        }
    }

    fn materialize(&self) -> String {
        match self {
            StringAggBuf::Plain(s) => s.clone(),
            StringAggBuf::Runs { len, parts } => {
                let mut out = String::with_capacity(*len);
                for (d, v, count) in parts {
                    for _ in 0..*count {
                        out.push_str(d);
                        out.push_str(v);
                    }
                }
                out
            }
        }
    }
}

pub(super) struct StringAgg {
    buf: Option<StringAggBuf>,
    /// First row's delimiter (mirrors PG `string_agg_transfn`'s leading bytes before `cursor`).
    first_delim: String,
}

impl StringAgg {
    pub(super) fn new() -> Self {
        Self { buf: None, first_delim: String::new() }
    }
}

impl AggState for StringAgg {
    fn partial(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn combine(&mut self, other: &dyn std::any::Any, _ctx: &FuncCtx) -> Result<()> {
        let other = super::super::same::<Self>(other)?;
        let Some(other_buf) = &other.buf else {
            return Ok(());
        };
        match &mut self.buf {
            None => {
                self.first_delim = other.first_delim.clone();
                self.buf = Some(match other_buf {
                    StringAggBuf::Plain(s) => StringAggBuf::Plain(s.clone()),
                    StringAggBuf::Runs { len, parts } => StringAggBuf::Runs {
                        len: *len,
                        parts: parts.iter().map(|(d, v, c)| (d.clone(), v.clone(), *c)).collect(),
                    },
                });
            }
            Some(buf) => {
                let extra = other.first_delim.len() + other_buf.len();
                crate::text::format::check_room(self.first_delim.len() + buf.len(), extra)?;
                buf.append_buf(&other.first_delim, other_buf);
            }
        }
        Ok(())
    }

    fn transition(&mut self, args: &[Datum], _ctx: &FuncCtx) -> Result<()> {
        let value = match arg(args, 0)? {
            Datum::Null => return Ok(()),
            Datum::Text(s) => s,
            other => return Err(unexpected("string_agg", other)),
        };
        let delim: &str = match arg(args, 1)? {
            Datum::Null => "",
            Datum::Text(d) => d.as_str(),
            other => return Err(unexpected("string_agg", other)),
        };
        match &mut self.buf {
            Some(buf) => {
                // PG `string_agg_transfn` keeps the first row's delimiter in its buffer, and counts it.
                crate::text::format::check_room(self.first_delim.len() + buf.len(), delim.len())?;
                crate::text::format::check_room(self.first_delim.len() + buf.len() + delim.len(), value.len())?;
                buf.push_pair(delim, value);
            }
            None => {
                crate::text::format::check_room(delim.len(), value.len())?;
                self.first_delim = delim.to_string();
                let first = if delim.len() >= 1024 || value.len() >= 1024 {
                    StringAggBuf::Runs {
                        len: value.len(),
                        parts: vec![(String::new(), value.clone(), 1)],
                    }
                } else {
                    StringAggBuf::Plain(value.clone())
                };
                self.buf = Some(first);
            }
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &FuncCtx) -> Result<Datum> {
        Ok(match &self.buf {
            Some(b) => Datum::Text(b.materialize()),
            None => Datum::Null,
        })
    }
}

pub(super) struct ByteaAgg {
    pub(super) buf: Option<Vec<u8>>,
    pub(super) first_delim: Vec<u8>,
}

impl AggState for ByteaAgg {
    fn partial(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn combine(&mut self, other: &dyn std::any::Any, _ctx: &FuncCtx) -> Result<()> {
        let other = super::super::same::<Self>(other)?;
        let Some(other_buf) = &other.buf else {
            return Ok(());
        };
        match &mut self.buf {
            None => {
                self.first_delim = other.first_delim.clone();
                self.buf = Some(other_buf.clone());
            }
            Some(buf) => {
                buf.extend_from_slice(&other.first_delim);
                buf.extend_from_slice(other_buf);
            }
        }
        Ok(())
    }

    fn transition(&mut self, args: &[Datum], _ctx: &FuncCtx) -> Result<()> {
        let value = match arg(args, 0)? {
            Datum::Null => return Ok(()),
            Datum::Bytea(b) => b,
            other => return Err(unexpected("string_agg", other)),
        };
        let empty: &[u8] = &[];
        let delim: &[u8] = match arg(args, 1)? {
            Datum::Null => empty,
            Datum::Bytea(d) => d.as_slice(),
            other => return Err(unexpected("string_agg", other)),
        };
        let next = match self.buf.take() {
            Some(mut buf) => {
                buf.extend_from_slice(delim);
                buf.extend_from_slice(value);
                buf
            }
            None => {
                self.first_delim = delim.to_vec();
                value.clone()
            }
        };
        self.buf = Some(next);
        Ok(())
    }

    fn finalize(&self, _ctx: &FuncCtx) -> Result<Datum> {
        Ok(match &self.buf {
            Some(b) => Datum::Bytea(b.clone()),
            None => Datum::Null,
        })
    }
}
