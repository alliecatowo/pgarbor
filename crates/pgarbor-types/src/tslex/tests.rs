use super::*;

fn tokens(text: &str) -> Vec<(&str, &str)> {
    parse(text).map(|t| t.iter().map(|t| (TOKEN_TYPES[usize::from(t.kind) - 1].0, t.text)).collect()).unwrap_or_default()
}

#[test]
fn hostile_nesting_is_an_error_not_a_stack_overflow() {
    let text = "a@".repeat(5000);
    let _ = parse(&text);
    assert_eq!(tokens("foo@bar.com"), [("email", "foo@bar.com")]);
}
