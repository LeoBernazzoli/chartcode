//! Rust `use` declarations, read as the paths they import.

/// The paths that the Rust `use` declaration `text` imports, each as its
/// names, or `None` if `text` is not a `use` declaration.
///
/// Groups are expanded, and an alias, a leading `::`, a trailing `*` and a
/// trailing `self` are dropped, so that each path ends at the module or the
/// item it imports: `pub use crate::{a::X, b::{self, Y as Z}};` imports
/// `crate::a::X`, `crate::b` and `crate::b::Y`.
pub(crate) fn use_paths(text: &str) -> Option<Vec<Vec<String>>> {
    let text = strip_comments(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let tree = strip_visibility(&text).strip_prefix("use")?;
    if !tree.starts_with([' ', ':', '{']) {
        return None;
    }
    let mut paths = Vec::new();
    expand_use_tree("", tree.trim_end_matches(';'), &mut paths);
    Some(paths)
}

/// Add the paths of the use tree `tree`, under the path `prefix`, to
/// `paths`. A group, `{...}`, can only end a tree.
fn expand_use_tree(prefix: &str, tree: &str, paths: &mut Vec<Vec<String>>) {
    let tree = tree.trim();
    if let (Some(open), Some(close)) = (tree.find('{'), tree.rfind('}'))
        && open < close
    {
        let group_prefix = format!("{prefix}{}", &tree[..open]);
        for subtree in split_outside_groups(&tree[open + 1..close]) {
            if !subtree.trim().is_empty() {
                expand_use_tree(&group_prefix, subtree, paths);
            }
        }
        return;
    }
    let path = format!("{prefix}{tree}");
    let unaliased = path.split(" as ").next().unwrap_or_default();
    let mut names: Vec<String> = unaliased
        .split("::")
        .map(|name| name.trim().trim_start_matches("r#").to_string())
        .filter(|name| !name.is_empty())
        .collect();
    if matches!(names.last().map(String::as_str), Some("*" | "self")) {
        names.pop();
    }
    if !names.is_empty() {
        paths.push(names);
    }
}

/// The parts of `list` between the commas that are not inside braces.
fn split_outside_groups(list: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0usize, 0);
    for (i, c) in list.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&list[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&list[start..]);
    parts
}

/// `text` without a leading visibility: `pub`, `pub(crate)`, `pub(in a)`.
fn strip_visibility(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("pub") else {
        return text;
    };
    let rest = rest.trim_start();
    match rest.strip_prefix('(') {
        Some(restricted) => restricted
            .split_once(')')
            .map_or(rest, |(_, after)| after.trim_start()),
        None => rest,
    }
}

/// `text` without its `//` and `/* */` comments. A `use` declaration has
/// no string literals, so every `/` starts a comment.
fn strip_comments(text: &str) -> String {
    let mut stripped = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, chars.peek()) {
            ('/', Some('/')) => {
                chars.by_ref().find(|&c| c == '\n');
                stripped.push('\n');
            }
            ('/', Some('*')) => {
                chars.next();
                let mut previous = ' ';
                chars.by_ref().find(|&c| {
                    let closes = previous == '*' && c == '/';
                    previous = c;
                    closes
                });
                stripped.push(' ');
            }
            _ => stripped.push(c),
        }
    }
    stripped
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The paths of a `use` declaration, as `a::b::c`.
    fn joined_paths(text: &str) -> Option<Vec<String>> {
        use_paths(text).map(|paths| paths.iter().map(|path| path.join("::")).collect())
    }

    #[test]
    fn test_use_paths() {
        let cases: [(&str, &[&str]); 10] = [
            ("use crate::model::Node;", &["crate::model::Node"]),
            (
                "pub use crate::walk::{WalkBuilder, WalkState};",
                &["crate::walk::WalkBuilder", "crate::walk::WalkState"],
            ),
            (
                "pub(crate) use self::inner::Item as Alias;",
                &["self::inner::Item"],
            ),
            (
                "pub(in crate::a) use super::b::{c::{D, E as _}, F};",
                &["super::b::c::D", "super::b::c::E", "super::b::F"],
            ),
            (
                "use crate::{a::X, b::{self, Y as Z}, c::*};",
                &["crate::a::X", "crate::b", "crate::b::Y", "crate::c"],
            ),
            (
                "use crate::{\n    a::X, // the first\n    /* the second */ b::Y,\n};",
                &["crate::a::X", "crate::b::Y"],
            ),
            ("use ::std::fmt;", &["std::fmt"]),
            ("use r#type::Kind;", &["type::Kind"]),
            ("use super::*;", &["super"]),
            (
                "use {grep_matcher::Matcher, ignore};",
                &["grep_matcher::Matcher", "ignore"],
            ),
        ];
        for (text, expected) in cases {
            let expected: Vec<String> = expected.iter().map(|path| path.to_string()).collect();
            assert_eq!(joined_paths(text), Some(expected), "{text}");
        }
        for text in [
            "import os",
            "from models import User",
            "using System.Text;",
            "useful();",
        ] {
            assert_eq!(use_paths(text), None, "{text}");
        }
    }
}
