//! The `.claude/rules/` files that give Claude Code a map of the project:
//! `project-map.md` and `decisions.md`, loaded in every session, and one
//! path-specific rule per file with more than three definitions.

use std::path::Path;

use crate::graph::KnowledgeGraph;
use crate::model::{Node, Source};
use crate::tier::ImportanceTier;

/// Write the rule files for `kg` into `rules_dir`. Run by `chartcode init`
/// and `chartcode sync-rules`.
pub fn sync_rules(kg: &KnowledgeGraph, rules_dir: &Path) {
    std::fs::create_dir_all(rules_dir).ok();
    std::fs::write(rules_dir.join("project-map.md"), generate_project_map(kg)).ok();
    std::fs::write(rules_dir.join("decisions.md"), generate_decisions_rule(kg)).ok();

    for file_path in collect_source_files(kg) {
        let entity_count = kg
            .all_nodes()
            .filter(|n| is_definition_in(n, &file_path))
            .count();
        if entity_count > 3 {
            let rule = generate_file_rule(kg, &file_path);
            let safe_name = file_path.replace(['/', '\\', '.'], "-");
            std::fs::write(rules_dir.join(format!("{}.md", safe_name)), rule).ok();
        }
    }
}

/// Whether `node` is a definition (not the file itself or an import)
/// extracted from `file_path`.
fn is_definition_in(node: &Node, file_path: &str) -> bool {
    matches!(&node.source, Source::CodeAnalysis { file } if file == file_path)
        && node.node_type != "File"
        && node.node_type != "Import"
}

/// Unique source file paths in the graph, sorted.
fn collect_source_files(kg: &KnowledgeGraph) -> Vec<String> {
    let files: std::collections::BTreeSet<&str> = kg
        .all_nodes()
        .filter_map(|n| match &n.source {
            Source::CodeAnalysis { file } => Some(file.as_str()),
            _ => None,
        })
        .collect();
    files.into_iter().map(String::from).collect()
}

/// Generate project-map.md: totals, then every file ranked by how often
/// its definitions are referenced.
pub fn generate_project_map(kg: &KnowledgeGraph) -> String {
    let files = collect_source_files(kg);
    let decision_count = kg
        .all_nodes()
        .filter(|n| {
            (n.node_type == "Decision" || n.node_type == "TechnicalFact")
                && n.tier == ImportanceTier::Critical
        })
        .count();

    let mut output = format!(
        "Project: {} files, {} entities, {} references\n",
        files.len(),
        kg.all_nodes().count(),
        kg.stats().edge_count
    );
    if decision_count > 0 {
        output.push_str(&format!(
            "Active architectural decisions: {} (chartcode explore <name>)\n",
            decision_count
        ));
    }
    output.push_str("Run `chartcode impact <entity>` before renaming or refactoring.\n\n");

    // (file, definitions, references to them)
    let mut file_stats: Vec<(&str, usize, usize)> = Vec::new();
    for file_path in &files {
        let entities = kg
            .all_nodes()
            .filter(|n| is_definition_in(n, file_path))
            .count();
        let refs_in: usize = kg
            .all_nodes()
            .filter(|n| {
                matches!(&n.source, Source::CodeAnalysis { file } if file == file_path)
                    && n.node_type != "File"
            })
            .map(|n| kg.inbound_reference_count(n.id))
            .sum();
        if entities > 0 {
            file_stats.push((file_path, entities, refs_in));
        }
    }
    // Most referenced first; `files` is sorted, so ties stay alphabetical.
    file_stats.sort_by_key(|&(_, _, refs_in)| std::cmp::Reverse(refs_in));

    output.push_str("Files by inbound references:\n");
    for (file, entities, refs_in) in &file_stats {
        let note = if *refs_in > 100 {
            " ← change with care"
        } else if *refs_in == 0 {
            " ← leaf module"
        } else {
            ""
        };
        output.push_str(&format!(
            "  {} ({} entities, {} refs IN){}\n",
            file, entities, refs_in, note
        ));
    }

    output
}

/// Generate decisions.md — imperative architectural decisions.
pub fn generate_decisions_rule(kg: &KnowledgeGraph) -> String {
    let mut output = String::new();

    let decisions: Vec<_> = kg
        .all_nodes()
        .filter(|n| {
            (n.node_type == "Decision" || n.node_type == "TechnicalFact")
                && (n.tier == ImportanceTier::Critical || n.tier == ImportanceTier::Significant)
                && n.superseded_by.is_none()
        })
        .collect();

    if decisions.is_empty() {
        output.push_str("No architectural decisions recorded yet.\n");
        output.push_str("Record one with /chartcode:decide.\n");
        return output;
    }

    for node in &decisions {
        let prefix = if node.tier == ImportanceTier::Critical {
            "DO NOT VIOLATE"
        } else {
            "NOTE"
        };
        output.push_str(&format!("{}: {}\n", prefix, node.definition));
    }

    output.push_str("\nRun `chartcode impact <entity>` before any rename or signature change.\n");
    output
}

/// Generate a path-specific rule file for a source file.
pub fn generate_file_rule(kg: &KnowledgeGraph, file_path: &str) -> String {
    let mut output = String::new();

    // YAML frontmatter
    output.push_str("---\npaths:\n");
    output.push_str(&format!("  - \"{}\"\n", file_path));
    output.push_str("---\n\n");

    // Definitions in this file, most referenced first
    let mut entities: Vec<&Node> = kg
        .all_nodes()
        .filter(|n| is_definition_in(n, file_path))
        .collect();
    entities.sort_by(|a, b| {
        let a_refs = kg.inbound_reference_count(a.id);
        let b_refs = kg.inbound_reference_count(b.id);
        b_refs.cmp(&a_refs).then_with(|| a.name.cmp(&b.name))
    });

    // Group by type
    let of_type = |types: &[&str]| -> Vec<&Node> {
        entities
            .iter()
            .copied()
            .filter(|e| types.contains(&e.node_type.as_str()))
            .collect()
    };
    let structs = of_type(&["Struct", "Enum", "Trait"]);
    let functions = of_type(&["Function", "Method"]);

    // Structs with field reference info
    for s in &structs {
        let refs_in = kg.inbound_reference_count(s.id);
        output.push_str(&format!("{}: {} refs IN\n", s.name, refs_in));

        // Find fields of this struct
        let prefix = format!("{}.", s.name);
        for field in entities
            .iter()
            .filter(|e| e.node_type == "Field" && e.name.starts_with(&prefix))
        {
            let field_short = field.name.strip_prefix(&prefix).unwrap_or(&field.name);
            let references = kg.references_to(field.id);
            let count = |ref_type| references.iter().filter(|r| r.ref_type == ref_type).count();
            let reads = count(crate::treesitter::RefType::ReadsField);
            let writes = count(crate::treesitter::RefType::WritesField);
            if reads > 0 || writes > 0 {
                output.push_str(&format!(
                    "  .{}: read in {} files, written in {}\n",
                    field_short, reads, writes
                ));
            }
        }
    }

    // Top functions/methods (limit to 10)
    if !functions.is_empty() {
        output.push('\n');
        for f in functions.iter().take(10) {
            let refs_in = kg.inbound_reference_count(f.id);
            if refs_in > 0 {
                output.push_str(&format!(
                    "{} ({}): {} refs IN\n",
                    f.name, f.node_type, refs_in
                ));
            }
        }
    }

    // Imperative instructions
    if !structs.is_empty() {
        output.push_str(
            "\nBEFORE CHANGING A TYPE: run `chartcode impact <name>` to see every reference.\n",
        );
    }
    if !functions.is_empty() {
        output.push_str("BEFORE RENAMING A FUNCTION: run `chartcode impact <name>` first.\n");
    }

    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::KnowledgeGraph;
    use crate::model::{Node, Source};
    use crate::tier::ImportanceTier;

    #[test]
    fn test_generate_project_map() {
        let mut kg = KnowledgeGraph::new();
        kg.reindex_file_with_references("src/model.rs", "pub struct Node { pub id: u64 }");
        kg.reindex_file_with_references("src/graph.rs", "fn test(n: Node) { let x = n.id; }");

        let map = generate_project_map(&kg);
        assert!(map.contains("model"), "Should mention model.rs: {}", map);
        assert!(map.contains("graph"), "Should mention graph.rs: {}", map);
        assert!(map.contains("refs IN"), "Should show ref counts: {}", map);
    }

    #[test]
    fn test_generate_decisions_rule() {
        let mut kg = KnowledgeGraph::new();
        let mut node = Node::new(
            1,
            "No decay for Critical".into(),
            "Decision".into(),
            "Critical tier never decays".into(),
            0.95,
            Source::Conversation,
        );
        node.tier = ImportanceTier::Critical;
        kg.add_node(node).unwrap();

        let rule = generate_decisions_rule(&kg);
        assert!(rule.contains("Critical tier never decays"));
        assert!(
            rule.contains("DO NOT VIOLATE: Critical tier never decays"),
            "{rule}"
        );
    }

    #[test]
    fn test_generate_decisions_empty() {
        let kg = KnowledgeGraph::new();
        let rule = generate_decisions_rule(&kg);
        assert!(rule.contains("No architectural decisions"), "{rule}");
    }

    #[test]
    fn test_generate_file_rule() {
        let mut kg = KnowledgeGraph::new();
        kg.reindex_file_with_references(
            "src/model.rs",
            r#"
pub struct Node {
    pub id: u64,
    pub confidence: f32,
    pub name: String,
    pub tier: u8,
}
"#,
        );
        kg.reindex_file_with_references("src/graph.rs", "fn r(n: &Node) { let c = n.confidence; }");

        let rule = generate_file_rule(&kg, "src/model.rs");
        assert!(rule.contains("paths:"), "Should have frontmatter: {}", rule);
        assert!(
            rule.contains("src/model.rs"),
            "Should reference file: {}",
            rule
        );
        assert!(rule.contains("Node"), "Should list Node struct: {}", rule);
    }

    #[test]
    fn test_sync_rules_writes_files() {
        let dir = tempfile::tempdir().unwrap();
        let rules_dir = dir.path().join(".claude").join("rules");

        let mut kg = KnowledgeGraph::new();
        kg.reindex_file_with_references(
            "src/model.rs",
            "pub struct Node { pub id: u64, pub name: String, pub tier: u8, pub confidence: f32 }",
        );
        kg.reindex_file_with_references("src/graph.rs", "fn r(n: Node) { let c = n.confidence; }");

        sync_rules(&kg, &rules_dir);

        assert!(rules_dir.join("project-map.md").exists());
        assert!(rules_dir.join("decisions.md").exists());
    }

    #[test]
    fn test_sync_rules_on_real_project() {
        let dir = tempfile::tempdir().unwrap();
        let rules_dir = dir.path().join(".claude").join("rules");

        let mut kg = KnowledgeGraph::new();
        crate::bootstrap::bootstrap_code(&mut kg);

        sync_rules(&kg, &rules_dir);

        let map = std::fs::read_to_string(rules_dir.join("project-map.md")).unwrap();
        assert!(map.contains(" entities, "), "Project map: {}", map);
        assert!(map.contains("refs IN"), "Project map: {}", map);
    }
}
