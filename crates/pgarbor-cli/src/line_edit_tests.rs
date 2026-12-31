use super::*;

fn rel(schema: &str, name: &str, visible: bool, kind: char) -> Relation {
    Relation { schema: schema.to_string(), name: name.to_string(), visible, kind }
}

fn names() -> Catalog {
    let s = |v: &str| v.to_string();
    Catalog {
        keywords: vec![s("from"), s("select")],
        schemas: vec![s("public"), s("sales")],
        relations: vec![rel("public", "orders", true, 'r'), rel("sales", "leads", false, 'r'), rel("public", "orders_pkey", true, 'i')],
        columns: vec![(s("public"), s("orders"), s("order_id"))],
        functions: vec![s("sum")],
        settings: vec![s("search_path")],
        branches: vec![s("feature/login"), s("main"), s("pr-42")],
    }
}

fn at(line: &str) -> Vec<String> {
    complete(line, line.len(), &SplitState::Empty, &names(), "").1
}

#[test]
fn completes_by_context() {
    assert_eq!(at("SEL"), ["SELECT"]);
    assert_eq!(at("sel"), ["select"]);
    assert_eq!(at("select * from or"), ["orders"]);
    assert_eq!(at("select * from sales."), ["sales.leads"]);
    assert_eq!(at("select orders.or"), ["orders.order_id"]);
    assert_eq!(at("set sea"), ["search_path"]);
    assert_eq!(at("\\dt"), ["\\dt"]);
    assert!(at("select 'sel").is_empty());
    assert!(at("select 1 -- sel").is_empty());
}

#[test]
fn completes_columns_through_aliases_and_schemas() {
    let names = names();
    let at = |line: &str, pending: &str| complete(line, line.len(), &SplitState::Empty, &names, pending);
    // The cursor sits before the FROM clause that names the alias.
    assert_eq!(complete("select o.or from orders o", 11, &SplitState::Empty, &names, ""), (7, vec!["o.order_id".to_string()]));
    assert_eq!(at("o.or", "select *\nfrom orders o\nwhere ").1, ["o.order_id"]);
    assert_eq!(at("select public.orders.or", "").1, ["public.orders.order_id"]);
    assert_eq!(at("select orders.or", "").1, ["orders.order_id"]);
    // The table is hidden under its alias.
    assert!(complete("select orders.or from orders o", 16, &SplitState::Empty, &names, "").1.is_empty());
    assert!(at("select * from orders_", "").1.is_empty());
}

#[test]
fn completes_meta_command_arguments() {
    assert_eq!(
        at("\\branch "),
        ["create", "delete", "diff", "list", "switch", "tree", "undo"]
    );
    assert_eq!(at("\\branch l"), ["list"]);
    assert_eq!(at("\\branch s"), ["switch"]);
    assert_eq!(at("\\branch switch "), ["feature/login", "main", "pr-42"]);
    assert_eq!(at("\\branch switch feature/"), ["feature/login"]);
    assert_eq!(at("\\branch delete pr-"), ["pr-42"]);
    assert_eq!(at("\\branch diff m"), ["main"]);
    assert_eq!(at("\\branch undo "), ["feature/login", "main", "pr-42"]);
    assert_eq!(at("\\branch create newb m"), ["main"]);
    assert!(at("\\branch create ").is_empty());
    assert_eq!(at("\\c f"), ["feature/login"]);
    assert_eq!(at("\\di "), ["orders_pkey", "public", "sales"]);
    assert_eq!(at("\\dt "), ["orders", "public", "sales"]);
    assert_eq!(at("\\dt+ or"), ["orders"]);
}

#[test]
fn completes_quoted_identifiers_holding_spaces_and_dots() {
    let s = String::from;
    let names = Catalog {
        schemas: vec![s("\"My.Shop\"")],
        relations: vec![rel("\"My.Shop\"", "\"Sales Orders\"", true, 'r')],
        columns: vec![(s("\"My.Shop\""), s("\"Sales Orders\""), s("\"Order Id\""))],
        ..Catalog::default()
    };
    let at = |line: &str| {
        let (start, found) = complete(line, line.len(), &SplitState::Empty, &names, "");
        (line[start..].to_string(), found)
    };
    assert_eq!(at("select * from \"Sales O"), (s("\"Sales O"), vec![s("\"Sales Orders\"")]));
    assert_eq!(
        at("select * from \"My.Shop\".\"Sales "),
        (s("\"My.Shop\".\"Sales "), vec![s("\"My.Shop\".\"Sales Orders\"")])
    );
    assert_eq!(
        at("select \"Sales Orders\".\"Order "),
        (s("\"Sales Orders\".\"Order "), vec![s("\"Sales Orders\".\"Order Id\"")])
    );
}

#[test]
fn light_theme_uses_its_own_number_and_comment_colors() {
    let keywords = vec!["select".to_string()];
    let light = highlight("select 1 -- c", &SplitState::Empty, &keywords, &palette(Theme::Light));
    assert_eq!(light, "\x1b[1;34mselect\x1b[0m \x1b[35m1\x1b[0m \x1b[38;5;242m-- c\x1b[0m");
    let dark = highlight("select 1 -- c", &SplitState::Empty, &keywords, &palette(Theme::Dark));
    assert_ne!(light, dark);
    assert!(dark.contains("\x1b[36m1"), "{dark}");
    assert!(dark.contains("\x1b[36m1"), "{dark}");
}

#[test]
fn highlights_quoted_identifiers_operators_and_meta_names() {
    let keywords = names().keywords;
    assert_eq!(
        highlight("select \"a b\" <> 1", &SplitState::Empty, &keywords, &palette(Theme::Dark)),
        "\x1b[1;34mselect\x1b[0m \x1b[33m\"a b\"\x1b[0m \x1b[35m<>\x1b[0m \x1b[36m1\x1b[0m"
    );
    assert_eq!(highlight("  \\dt orders", &SplitState::Empty, &keywords, &palette(Theme::Dark)), "  \x1b[1;35m\\dt\x1b[0m orders");
    assert_eq!(highlight("\\", &SplitState::Empty, &keywords, &palette(Theme::Dark)), "\x1b[1;35m\\\x1b[0m");
    assert_eq!(highlight("a(b), c;", &SplitState::Empty, &keywords, &palette(Theme::Dark)), "a(b), c;");
    // The rest of a dollar-quoted body is one string, and SQL after its closing tag is colored.
    assert_eq!(
        highlight("select 2 $body$ from t", &SplitState::InDollarQuote("$body$".into()), &keywords, &palette(Theme::Dark)),
        "\x1b[32mselect 2 $body$\x1b[0m \x1b[1;34mfrom\x1b[0m t"
    );
}

#[test]
fn hints_the_newest_single_line_entry_at_the_end_of_the_line() {
    let mut history = DefaultHistory::new();
    history.add("select 1").unwrap();
    history.add("select * from t\nwhere x").unwrap();
    history.add("select 12").unwrap();
    assert_eq!(history_hint("sel", 3, &history).as_deref(), Some("ect 12"));
    assert_eq!(history_hint("select 1", 8, &history).as_deref(), Some("2"));
    assert_eq!(history_hint("select * from", 13, &history), None);
    assert_eq!(history_hint("sel", 2, &history), None);
    assert_eq!(history_hint("   ", 3, &history), None);
    assert_eq!(history_hint("zzz", 3, &history), None);
}

#[test]
fn highlights_tokens_and_continuation_lines() {
    let keywords = names().keywords;
    assert_eq!(
        highlight("select x, 'a'", &SplitState::Empty, &keywords, &palette(Theme::Dark)),
        "\x1b[1;34mselect\x1b[0m x, \x1b[32m'a'\x1b[0m"
    );
    assert_eq!(
        highlight("b' from t", &SplitState::InSingleQuote, &keywords, &palette(Theme::Dark)),
        "\x1b[32mb'\x1b[0m \x1b[1;34mfrom\x1b[0m t"
    );
}
