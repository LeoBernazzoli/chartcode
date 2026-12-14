//! A flat text index of the graph for impact checks that must not load it.
//!
//! `chartcode init` and `chartcode build-index` write the index next to the
//! graph file (`knowledge.idx`); `chartcode quick-impact` reads it. Each line
//! has the form
//!
//! ```text
//! name|type|inbound_refs|file1,file2,...
//! ```
//!
//! where `name` is the short entity name (`password_hash` for
//! `User.password_hash`) and the file list holds at most ten file names.

use crate::graph::KnowledgeGraph;
use std::collections::{BTreeSet, HashMap};

/// Entity types worth listing in the index.
const INDEXED_TYPES: &[&str] = &[
    "Function", "Method", "Struct", "Field", "Enum", "Trait", "Const",
];

/// Shortest entity name that is indexed or matched.
const MIN_NAME_LEN: usize = 3;

/// Most files listed per index line.
const MAX_FILES: usize = 10;

/// Build the index text: one sorted line per entity with inbound references.
pub fn build(kg: &KnowledgeGraph) -> String {
    // short name -> (entity type, inbound reference count, referencing files)
    let mut entries: HashMap<String, (String, usize, BTreeSet<String>)> = HashMap::new();

    for node in kg.all_nodes() {
        let name = short_name(&node.name);
        if INDEXED_TYPES.contains(&node.node_type.as_str()) && name.len() >= MIN_NAME_LEN {
            entries
                .entry(name.to_string())
                .or_insert_with(|| (node.node_type.clone(), 0, BTreeSet::new()));
        }
    }

    for node in kg.all_nodes() {
        let Some(entry) = entries.get_mut(short_name(&node.name)) else {
            continue;
        };
        let inbound = kg.inbound_reference_count(&node.name);
        if inbound == 0 {
            continue;
        }
        entry.1 = entry.1.max(inbound);
        for reference in kg.references_to(&node.name) {
            let file = std::path::Path::new(&reference.source_file)
                .file_name()
                .and_then(|f| f.to_str())
                .unwrap_or(&reference.source_file);
            entry.2.insert(file.to_string());
        }
    }

    let mut lines: Vec<String> = entries
        .into_iter()
        .filter(|(_, (_, count, _))| *count > 0)
        .map(|(name, (entity_type, count, files))| {
            let files: Vec<String> = files.into_iter().take(MAX_FILES).collect();
            format!("{}|{}|{}|{}", name, entity_type, count, files.join(","))
        })
        .collect();
    lines.sort();
    lines.join("\n")
}

/// Report the indexed entities whose names appear in `old_string`,
/// one `⚠️ name: N refs in files` line each. Empty when nothing matches.
pub fn lookup(index: &str, old_string: &str) -> String {
    let mut report = String::new();
    for line in index.lines() {
        let parts: Vec<&str> = line.splitn(4, '|').collect();
        if let [name, _entity_type, count, files] = parts[..]
            && name.len() >= MIN_NAME_LEN
            && old_string.contains(name)
        {
            report.push_str(&format!("⚠️ {}: {} refs in {}\n", name, count, files));
        }
    }
    report
}

/// Last segment of a dotted name: `User.password_hash` -> `password_hash`.
fn short_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_graph() -> KnowledgeGraph {
        let mut kg = KnowledgeGraph::new();
        kg.reindex_file_with_references("src/model.rs", "pub struct Node { pub confidence: f32 }");
        kg.reindex_file_with_references(
            "src/graph.rs",
            "fn score(n: &Node) -> f32 { n.confidence }",
        );
        kg.reindex_file_with_references("src/a.rs", "fn a(n: Node) {}");
        kg
    }

    #[test]
    fn build_lists_referenced_entities_with_their_files() {
        let index = build(&sample_graph());
        let node_line = index
            .lines()
            .find(|line| line.starts_with("Node|"))
            .unwrap_or_else(|| panic!("Node missing from index:\n{index}"));
        let fields: Vec<&str> = node_line.split('|').collect();
        assert_eq!(fields[1], "Struct");
        assert!(fields[2].parse::<usize>().unwrap() >= 2, "{node_line}");
        let files: Vec<&str> = fields[3].split(',').collect();
        assert!(
            files.contains(&"a.rs") && files.contains(&"graph.rs"),
            "{node_line}"
        );
        assert!(
            index
                .lines()
                .any(|line| line.starts_with("confidence|Field|")),
            "field indexed by its short name:\n{index}"
        );
    }

    #[test]
    fn build_skips_entities_without_references() {
        let mut kg = KnowledgeGraph::new();
        kg.reindex_file_with_references("src/lonely.rs", "fn lonely() {}");
        assert_eq!(build(&kg), "");
    }

    #[test]
    fn lookup_reports_names_found_in_the_edited_text() {
        let index = "Node|Struct|2|a.rs,graph.rs\nother|Function|1|b.rs";
        assert_eq!(
            lookup(index, "pub struct Node {"),
            "⚠️ Node: 2 refs in a.rs,graph.rs\n"
        );
        assert_eq!(lookup(index, "let x = 1;"), "");
    }

    #[test]
    fn lookup_ignores_malformed_lines_and_short_names() {
        let index = "broken line\nab|Function|9|x.rs";
        assert_eq!(lookup(index, "ab broken line"), "");
    }
}
