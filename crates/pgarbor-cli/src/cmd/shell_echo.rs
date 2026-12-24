//! psql's text and environment commands: `\echo`, `\qecho`, `\warn`, `\setenv` and `\getenv`.

/// The words of a command's argument: split at white space outside quotes. Single quotes keep white
/// space inside a word, and a doubled quote inside them is one quote; the quotes are removed. Double
/// quotes stay in the word with their white space, as psql keeps a quoted identifier whole.
pub fn words(arg: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quoted = false;
    let mut dquoted = false;
    let mut chars = arg.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if !quoted => {
                dquoted = !dquoted;
                word.push('"');
                in_word = true;
            }
            '\'' if dquoted => word.push('\''),
            '\'' if quoted && chars.peek() == Some(&'\'') => {
                chars.next();
                word.push('\'');
            }
            '\'' => {
                quoted = !quoted;
                in_word = true;
            }
            c if c.is_whitespace() && !quoted && !dquoted => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            c => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

/// Whether a command reads its argument as words (`words`), so that backtick output must be quoted
/// to keep its white space.
pub fn splits_words(command: &str) -> bool {
    matches!(command, "echo" | "qecho" | "warn" | "set" | "setenv" | "getenv")
}

/// Backtick output as one word for `words`: quoted so its white space stays, with quotes doubled.
/// Empty output adds no word.
pub fn quote_word(output: &str) -> String {
    if output.is_empty() { String::new() } else { format!("'{}'", output.replace('\'', "''")) }
}

/// The text `\echo` and `\qecho` print for an argument, and whether a newline follows it. A first
/// word of `-n` suppresses the newline.
pub fn echo_text(arg: &str) -> (String, bool) {
    let mut words = words(arg);
    let newline = !(words.first().is_some_and(|word| word == "-n"));
    if !newline {
        words.remove(0);
    }
    (words.join(" "), newline)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_joins_words_and_honours_quotes_and_dash_n() {
        assert_eq!(echo_text("a  b"), ("a b".to_string(), true));
        assert_eq!(echo_text("'a  b' c"), ("a  b c".to_string(), true));
        assert_eq!(echo_text("-n x"), ("x".to_string(), false));
        assert_eq!(echo_text("'it''s'"), ("it's".to_string(), true));
        assert_eq!(echo_text(""), (String::new(), true));
    }

    #[test]
    fn backtick_output_keeps_its_white_space() {
        // psql: \echo x`printf '  c  '`y prints "x  c  y"; empty output adds no word.
        assert_eq!(echo_text(&format!("x{}y", quote_word("  c  "))), ("x  c  y".to_string(), true));
        assert_eq!(echo_text(&format!("a {}", quote_word(""))), ("a".to_string(), true));
        assert_eq!(echo_text(&quote_word("it's")), ("it's".to_string(), true));
    }

    #[test]
    fn double_quotes_keep_white_space_and_quotes() {
        // psql: `\set a 'p q' r "s t"` then `\echo [:a]` prints `[p qr"s t"]`; a quoted identifier stays whole.
        assert_eq!(words("a 'p q' r \"s t\""), ["a", "p q", "r", "\"s t\""]);
        assert_eq!(words("\"My Col\""), ["\"My Col\""]);
        assert_eq!(words("\"it's\" 'x'"), ["\"it's\"", "x"]);
    }
}
