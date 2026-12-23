//! `pgarbor branch list --tree`: the branches drawn as a tree of their parents, one line each.
//! A branch whose parent is not listed (its parent is deleted, or the list is filtered) is a root,
//! so every branch appears exactly once. Pure: the caller decides the rows and the glyph set.
use std::collections::{BTreeMap, HashSet};

/// One branch to draw. `parent` is the parent's name; `marks` is printed after the name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub name: String,
    pub parent: Option<String>,
    pub marks: String,
}

/// Box-drawing glyphs, or plain ASCII when the terminal cannot be trusted with them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Glyphs {
    pub branch: &'static str,
    pub last: &'static str,
    pub pipe: &'static str,
    pub gap: &'static str,
}

pub const UNICODE: Glyphs = Glyphs { branch: "├── ", last: "└── ", pipe: "│   ", gap: "    " };
pub const ASCII: Glyphs = Glyphs { branch: "|-- ", last: "`-- ", pipe: "|   ", gap: "    " };

/// Unicode glyphs only on a terminal whose locale is UTF-8. Piped output is always ASCII.
pub fn glyphs_for(terminal: bool, locale: Option<&str>) -> Glyphs {
    let utf8 = locale.is_some_and(|l| { let l = l.to_ascii_lowercase(); l.contains("utf-8") || l.contains("utf8") });
    if terminal && utf8 { UNICODE } else { ASCII }
}

/// The locale that decides the glyphs: the first non-empty of `LC_ALL`, `LC_CTYPE`, `LANG`.
pub fn locale_from_env() -> Option<String> {
    ["LC_ALL", "LC_CTYPE", "LANG"].iter().filter_map(|k| std::env::var(k).ok()).find(|v| !v.is_empty())
}

/// Draw `nodes` as a tree, one line per branch, each line ending without a newline.
/// Roots and siblings are in name order. A branch in a parent cycle is drawn as a root.
pub fn render(nodes: &[Node], glyphs: Glyphs) -> String {
    let names: HashSet<&str> = nodes.iter().map(|n| n.name.as_str()).collect();
    let mut children: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    let mut roots: Vec<usize> = Vec::new();
    for (i, node) in nodes.iter().enumerate() {
        match node.parent.as_deref() {
            Some(p) if p != node.name && names.contains(p) => children.entry(p).or_default().push(i),
            _ => roots.push(i),
        }
    }
    let by_name = |a: &usize, b: &usize| nodes[*a].name.cmp(&nodes[*b].name);
    roots.sort_by(by_name);
    for kids in children.values_mut() { kids.sort_by(by_name); }
    let mut seen = vec![false; nodes.len()];
    let mut lines: Vec<String> = Vec::with_capacity(nodes.len());
    for &root in &roots {
        if !seen[root] { draw(nodes, &children, glyphs, root, "", None, &mut seen, &mut lines); }
    }
    // Anything still unseen is part of a parent cycle: show it as a root rather than drop it.
    for i in 0..nodes.len() {
        if !seen[i] { draw(nodes, &children, glyphs, i, "", None, &mut seen, &mut lines); }
    }
    lines.join("\n")
}

#[allow(clippy::too_many_arguments)]
fn draw(nodes: &[Node], children: &BTreeMap<&str, Vec<usize>>, glyphs: Glyphs, idx: usize, prefix: &str,
        last: Option<bool>, seen: &mut [bool], lines: &mut Vec<String>) {
    seen[idx] = true;
    let node = &nodes[idx];
    let connector = match last { None => "", Some(true) => glyphs.last, Some(false) => glyphs.branch };
    let marks = if node.marks.is_empty() { String::new() } else { format!(" {}", node.marks) };
    lines.push(format!("{prefix}{connector}{}{marks}", node.name));
    let child_prefix = match last { None => prefix.to_string(), Some(true) => format!("{prefix}{}", glyphs.gap), Some(false) => format!("{prefix}{}", glyphs.pipe) };
    let kids: Vec<usize> = children.get(node.name.as_str()).map(|v| v.iter().copied().filter(|&k| !seen[k]).collect()).unwrap_or_default();
    let count = kids.len();
    for (n, kid) in kids.into_iter().enumerate() {
        if seen[kid] { continue; }
        draw(nodes, children, glyphs, kid, &child_prefix, Some(n + 1 == count), seen, lines);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, parent: Option<&str>, marks: &str) -> Node {
        Node { name: name.into(), parent: parent.map(String::from), marks: marks.into() }
    }

    #[test]
    fn draws_parents_above_children_with_ascii_glyphs() {
        let nodes = vec![
            node("main", None, "*"),
            node("feature/auth", Some("main"), ""),
            node("feature/auth-2", Some("feature/auth"), ""),
            node("hotfix", Some("main"), ""),
        ];
        let text = render(&nodes, ASCII);
        assert_eq!(text, "main *\n|-- feature/auth\n|   `-- feature/auth-2\n`-- hotfix");
    }

    #[test]
    fn unicode_glyphs_and_deleted_marks() {
        let nodes = vec![node("main", None, "*"), node("old", Some("main"), "[deleted]")];
        assert_eq!(render(&nodes, UNICODE), "main *\n└── old [deleted]");
    }

    #[test]
    fn orphans_become_roots_and_cycles_are_not_lost() {
        let nodes = vec![node("a", Some("b"), ""), node("b", Some("a"), ""), node("gone", Some("deleted-parent"), "")];
        let text = render(&nodes, ASCII);
        let mut names: Vec<&str> = text.lines().filter_map(|l| l.split_whitespace().last()).collect();
        names.sort();
        assert_eq!(names, vec!["a", "b", "gone"]);
        assert_eq!(text.lines().count(), 3);
    }

    #[test]
    fn glyphs_need_a_terminal_and_a_utf8_locale() {
        assert_eq!(glyphs_for(true, Some("en_US.UTF-8")), UNICODE);
        assert_eq!(glyphs_for(true, Some("C")), ASCII);
        assert_eq!(glyphs_for(false, Some("en_US.UTF-8")), ASCII);
        assert_eq!(glyphs_for(true, None), ASCII);
    }
}
