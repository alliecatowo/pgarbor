//! psql's text and environment commands: `\echo`, `\qecho`, `\warn`, `\setenv` and `\getenv`.

/// The words of a command's argument: split at white space, with single quotes keeping white
/// space inside a word (a doubled quote inside quotes is one quote). Quotes are removed.
pub fn words(arg: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quoted = false;
    let mut chars = arg.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' if quoted && chars.peek() == Some(&'\'') => {
                chars.next();
                word.push('\'');
            }
            '\'' => {
                quoted = !quoted;
                in_word = true;
            }
            c if c.is_whitespace() && !quoted => {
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
}
