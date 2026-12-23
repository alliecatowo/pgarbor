//! Whether a path's result can change with the `TimeZone` setting (PG `jspIsMutable`).
use super::{JsonPath, Method, Node, Step};
use crate::oids;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    NonDateTime,
    Unknown,
    Zoned,
    NonZoned,
}

struct Walk<'a> {
    /// The type of each `PASSING` variable.
    vars: &'a [(&'a str, u32)],
    lax: bool,
    mutable: bool,
}

/// An index expression may only hold a path for which this is false.
pub fn is_mutable(path: &JsonPath, vars: &[(&str, u32)]) -> bool {
    let mut walk = Walk { vars, lax: !path.strict, mutable: false };
    walk.node(&path.expr, Status::NonDateTime);
    walk.mutable
}

impl Walk<'_> {
    /// `current` is the status of `@`.
    fn node(&mut self, node: &Node, current: Status) -> Status {
        match node {
            Node::Current => current,
            Node::Variable(name) => match self.vars.iter().find(|(n, _)| n == name).map(|v| v.1) {
                Some(oids::DATE | oids::TIME | oids::TIMESTAMP) => Status::NonZoned,
                Some(oids::TIMETZ | oids::TIMESTAMPTZ) => Status::Zoned,
                _ => Status::NonDateTime,
            },
            Node::Compare(_, a, b) => {
                let (a, b) = (self.node(a, current), self.node(b, current));
                if a != Status::NonDateTime && b != Status::NonDateTime && (a == Status::Unknown || b == Status::Unknown || a != b) {
                    self.mutable = true;
                }
                Status::NonDateTime
            }
            Node::And(a, b) | Node::Or(a, b) | Node::StartsWith(a, b) | Node::Arith(_, a, b) => {
                self.node(a, current);
                self.node(b, current);
                Status::NonDateTime
            }
            Node::Not(a) | Node::IsUnknown(a) | Node::Exists(a) | Node::Plus(a) | Node::Minus(a) => {
                self.node(a, current);
                Status::NonDateTime
            }
            Node::LikeRegex { expr, .. } => {
                self.node(expr, current);
                Status::NonDateTime
            }
            Node::Chain(base, steps) => {
                let mut status = self.node(base, current);
                for step in steps {
                    status = self.step(step, status, current);
                }
                status
            }
            Node::Null | Node::Bool(_) | Node::Number(_) | Node::String(_) | Node::Root | Node::Last => Status::NonDateTime,
        }
    }

    fn step(&mut self, step: &Step, status: Status, current: Status) -> Status {
        match step {
            Step::Filter(predicate) => {
                self.node(predicate, status);
                status
            }
            Step::Index(subscripts) => {
                for (from, to) in subscripts {
                    self.node(from, current);
                    if let Some(to) = to {
                        self.node(to, current);
                    }
                }
                status
            }
            Step::AnyArray if self.lax => status,
            Step::Any(first, _) if *first == 0 => status,
            Step::Key(_) | Step::AnyKey | Step::AnyArray | Step::Any(..) => Status::NonDateTime,
            Step::Method(Method::Datetime(None)) => Status::Unknown,
            Step::Method(Method::Datetime(Some(template))) => {
                let template = template.to_ascii_uppercase();
                if template.contains("TZ") || template.contains("OF") {
                    Status::Zoned
                } else {
                    Status::NonZoned
                }
            }
            Step::Method(Method::Date | Method::Time(_) | Method::TimeTz(_) | Method::Timestamp(_) | Method::TimestampTz(_)) => {
                self.mutable = true;
                Status::NonZoned
            }
            Step::Method(_) => Status::NonDateTime,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn datetime_paths_as_postgresql_classes_them() {
        let mutable = |p: &str| is_mutable(&super::super::parse::parse(p).expect("path"), &[("x", oids::TIMESTAMPTZ)]);
        assert!(mutable("$.time()"));
        assert!(mutable("$.datetime(\"HH:MI\") < $x"));
        assert!(mutable("$.datetime() < $.datetime()"));
        assert!(!mutable("$.datetime(\"HH:MI TZH\") < $x"));
        assert!(!mutable("$.a[0]"));
    }
}
