//! The query identifier of an analyzed statement (PostgreSQL `queryjumblefuncs.c`).
//!
//! The number is not PostgreSQL's (it does not promise one across builds); which statements share it
//! is. The bound tree is read back from its `Debug` form, so that a field added to the tree counts
//! until it is listed here as one PostgreSQL ignores (`query_jumble_ignore`):
//! constants keep their type and lose their value, lists of constants and parameters in `ARRAY[..]`
//! and `IN (..)` are one whatever their length, and source positions, output names, window names and
//! the OIDs of the relations (their names in the query count) are left out.
use std::fmt::Write as _;

use crate::ir::stmt::BoundStatement;

/// FNV-1a, so that a statement has the same identifier in every run of the server.
const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const PRIME: u64 = 0x0000_0100_0000_01b3;

/// Fields that never count.
const IGNORED: [&str; 8] =
    ["pos", "position", "positions", "arg_positions", "location", "notices", "access", "origin"];
/// Fields that do not count in one kind of node.
const IGNORED_IN: [(&str, &str); 10] = [
    ("TargetEntry", "name"),
    ("OutputColumn", "name"),
    ("WindowDef", "name"),
    ("RangeEntry", "columns"),
    ("RangeEntry", "visible"),
    ("RangeEntry", "written_alias"),
    ("Relation", "oid"),
    ("Relation", "schema"),
    ("Relation", "name"),
    ("BoundQuery", "output"),
];

/// The identifier of `statement`, never zero, which means none.
pub fn query_id(statement: &BoundStatement) -> i64 {
    let mut reader = Reader { stack: vec![Node::default()], word: String::new() };
    for c in DebugTokens::of(statement).0.chars() {
        reader.push(c);
    }
    reader.finish() as i64
}

struct DebugTokens(String);

impl DebugTokens {
    fn of(statement: &BoundStatement) -> DebugTokens {
        let mut out = String::new();
        // Writing to a String cannot fail.
        let _ = write!(out, "{statement:?}");
        DebugTokens(out)
    }
}

/// A node being read: `Name { field: value, .. }`, `Name(value, ..)` or `[value, ..]`.
#[derive(Default)]
struct Node {
    name: String,
    /// The field whose value comes next.
    field: Option<String>,
    /// The hashes of the values that count, each with its field.
    values: Vec<(Option<String>, u64)>,
    /// How many values were read, and how many of them are constants or parameters.
    len: usize,
    constants: usize,
    /// Set for a constant or parameter and for what only converts one.
    constant: bool,
    string: Option<bool>,
}

struct Reader {
    stack: Vec<Node>,
    word: String,
}

fn hash_bytes(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes.iter().chain(&[0]) {
        hash = (hash ^ u64::from(*byte)).wrapping_mul(PRIME);
    }
    hash
}

impl Reader {
    fn push(&mut self, c: char) {
        let Some(top) = self.stack.last_mut() else { return };
        if let Some(escaped) = top.string {
            self.word.push(c);
            top.string = match c {
                _ if escaped => Some(false),
                '\\' => Some(true),
                '"' | '\'' if self.word.starts_with(c) => None,
                _ => Some(false),
            };
            return;
        }
        match c {
            '"' | '\'' => {
                top.string = Some(false);
                self.word.push(c);
            }
            '{' | '(' | '[' => {
                let name = std::mem::take(&mut self.word).trim().to_string();
                self.stack.push(Node { name, ..Node::default() });
            }
            ':' => top.field = Some(std::mem::take(&mut self.word).trim().to_string()),
            ',' => self.value(),
            '}' | ')' | ']' => {
                self.value();
                self.close();
            }
            ' ' if self.word.is_empty() => {}
            _ => self.word.push(c),
        }
    }

    /// The word read, if any, is a value of the node on top.
    fn value(&mut self) {
        let word = std::mem::take(&mut self.word);
        let word = word.trim();
        if !word.is_empty() {
            self.add(hash_bytes(OFFSET, word.as_bytes()), false);
        }
    }

    fn add(&mut self, hash: u64, constant: bool) {
        let Some(top) = self.stack.last_mut() else { return };
        let field = top.field.take();
        top.len += 1;
        top.constants += usize::from(constant);
        // What a node that converts a constant converts, and the variant of an expression.
        if constant && matches!(field.as_deref(), Some("kind" | "arg") | None) {
            top.constant = true;
        }
        let ignored = field.as_deref().is_some_and(|f| {
            IGNORED.contains(&f) || IGNORED_IN.contains(&(top.name.as_str(), f))
        });
        if !ignored {
            top.values.push((field, hash));
        }
    }

    fn close(&mut self) {
        if self.stack.len() < 2 {
            return;
        }
        let Some(node) = self.stack.pop() else { return };
        let mut hash = hash_bytes(OFFSET, node.name.as_bytes());
        let constant = match node.name.as_str() {
            "Const" | "Param" => true,
            // Only an implicit or explicit conversion of a constant counts as one.
            "Cast" | "CastExpr" | "Some" | "BoundExpr" => node.constant,
            _ => false,
        };
        // PostgreSQL squashes a list of two or more constants and parameters.
        let squashed = node.name.is_empty()
            && node.len >= 2
            && node.constants == node.len
            && self.stack.last().is_some_and(|parent| parent.name == "ArrayExpr");
        if node.name != "Const" {
            // Whether the list held constants or parameters, and how many, does not count.
            let values = if squashed { &[][..] } else { node.values.as_slice() };
            for (field, value) in values {
                hash = hash_bytes(hash, field.as_deref().unwrap_or("").as_bytes());
                hash = hash_bytes(hash, &value.to_le_bytes());
            }
            if squashed {
                hash = hash_bytes(hash, b"squashed");
            }
        }
        self.add(hash, constant);
    }

    fn finish(mut self) -> u64 {
        self.value();
        self.stack.first().and_then(|root| root.values.first()).map_or(1, |(_, hash)| (*hash).max(1))
    }
}
