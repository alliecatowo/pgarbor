//! Text-search lexical analysis: the `default` parser, the five dictionary templates and the
//! per-configuration lexeme pipeline. Catalog objects (names, owners, mappings) live in
//! `pgarbor-catalog`; this module only turns text into tokens and lexemes.
//!
//! `tsvector`/`tsquery` builders start from [`Analyzer::analyze`].

mod analyze;
mod chartab;
mod dict;
mod files;
mod ispell;
pub mod parser;
mod thesaurus;

pub(crate) use dict::snowball_stem;
pub use analyze::{Analysis, Analyzer, Word};
pub use dict::{deserialize_options, serialize_options, DictOption, Dictionary, Lexeme, OptionValue, Template};
pub use parser::{parse, Token, TOKEN_TYPES};

#[cfg(test)]
mod tests;
