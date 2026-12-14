//! Impact analysis: what depends on an entity, and what an edit touches.

use crate::accuracy::normalize_file_path;
use crate::graph::{Direction, KnowledgeGraph, Neighbor};
use crate::hook::{EditInput, pre_tool_use_context};
use crate::model::{Node, Source};
use crate::patterns::format_impact_report;
use std::collections::BTreeSet;

/// Shortest name matched against an edit when the entity is defined in the
/// edited file.
const MIN_NAME_LEN_IN_FILE: usize = 3;

/// Shortest name matched against an edit when nothing in the edited file
/// matches and the whole graph is searched; longer, to skip common words.
const MIN_NAME_LEN_ANY_FILE: usize = 6;

/// Markdown report of everything connected to `entity_name`, for
/// `chartcode impact`. With `depth > 1` it also lists second-hop neighbours.
pub fn impact_analysis(kg: &KnowledgeGraph, entity_name: &str, depth: usize) -> String {
    let matching_nodes = resolve_matching_nodes(kg, entity_name);
    let Some(first) = matching_nodes.first() else {
        return format!("No entity found: {}", entity_name);
    };
    let matching_ids: Vec<u64> = matching_nodes.iter().map(|n| n.id).collect();
    let mut output = format!("## Impact: {}\n\n", first.name);

    // Neighbours of all matching nodes, each listed once.
    let mut all_neighbors: Vec<Neighbor> = matching_ids
        .iter()
        .flat_map(|&id| kg.neighbors(id))
        .collect();
    all_neighbors.sort_by(|a, b| neighbor_key(a).cmp(&neighbor_key(b)));
    all_neighbors.dedup_by(|a, b| neighbor_key(a) == neighbor_key(b));

    if all_neighbors.is_empty() {
        output.push_str("No references found.\n");
        return output;
    }

    output.push_str(&format!("**References ({}):**\n", all_neighbors.len()));
    let mut warnings: Vec<String> = Vec::new();

    for n in &all_neighbors {
        let dir_symbol = match n.direction {
            Direction::Outgoing => "→",
            Direction::Incoming => "←",
        };
        output.push_str(&format!(
            "- {} **{}** ({}) [{}] in {}\n",
            dir_symbol,
            n.node.name,
            n.relation_type,
            n.node.node_type,
            location(&n.node.source)
        ));
        detect_breaking_changes(
            &n.node.source,
            &n.node.name,
            &n.node.node_type,
            &mut warnings,
        );
    }

    if depth > 1 {
        let mut indirect: Vec<String> = Vec::new();
        for n in &all_neighbors {
            for n2 in kg.neighbors(n.node.id) {
                if !matching_ids.contains(&n2.node.id) {
                    indirect.push(format!(
                        "- {} → {} ({}) in {}",
                        n.node.name,
                        n2.node.name,
                        n2.relation_type,
                        location(&n2.node.source)
                    ));
                }
            }
        }
        indirect.sort();
        indirect.dedup();
        if !indirect.is_empty() {
            output.push_str(&format!("\n**Indirect ({}):**\n", indirect.len()));
            for line in &indirect {
                output.push_str(line);
                output.push('\n');
            }
        }
    }

    if !warnings.is_empty() {
        output.push_str("\n**Breaking Changes:**\n");
        for w in &warnings {
            output.push_str(&format!("- {}\n", w));
        }
    }

    output
}

/// Files with a code reference to `entity_name`, normalized. This is what
/// the accuracy benchmark compares against its expected file lists.
pub fn reference_files_for_entity(kg: &KnowledgeGraph, entity_name: &str) -> BTreeSet<String> {
    let target_ids: BTreeSet<u64> = resolve_matching_nodes(kg, entity_name)
        .into_iter()
        .map(|node| node.id)
        .collect();
    if target_ids.is_empty() {
        return BTreeSet::new();
    }

    kg.edges
        .iter()
        .filter(|edge| target_ids.contains(&edge.to))
        .filter_map(|edge| match &edge.source {
            Source::CodeAnalysis { file } => Some(normalize_file_path(file)),
            _ => None,
        })
        .collect()
}

/// PreToolUse hook response for an Edit/Write call, or an empty string.
///
/// Finds the entities whose names occur in the replaced text, preferring
/// those defined in the edited file, and reports the code that references
/// them, grouped by kind of use. The output is empty (so the hook stays
/// silent) for invalid payloads, calls without `old_string`, and edits
/// that nothing else depends on.
pub fn impact_for_edit(kg: &KnowledgeGraph, hook_payload: &str) -> String {
    let Some(edit) = EditInput::parse(hook_payload) else {
        return String::new();
    };
    if edit.old_string.is_empty() {
        return String::new();
    }

    let mut entities: Vec<&str> = Vec::new();
    let mut references = Vec::new();
    for node in edited_entities(kg, &edit) {
        let refs = kg.references_to(node.id);
        if !refs.is_empty() {
            entities.push(&node.name);
            references.extend(refs);
        }
    }
    if references.is_empty() {
        return String::new();
    }
    // Same-named entities are adjacent: edited_entities sorts by name.
    entities.dedup();
    pre_tool_use_context(&format_impact_report(&entities.join(", "), &references))
}

/// Entities an edit touches, sorted by name: those defined in the edited
/// file whose short name occurs in the replaced text, or, when there are
/// none, any code entity or recorded decision whose (longer) short name
/// does.
fn edited_entities<'a>(kg: &'a KnowledgeGraph, edit: &EditInput) -> Vec<&'a Node> {
    let mentioned = |node: &Node, min_len: usize| {
        let name = node.short_name();
        name.len() >= min_len && edit.old_string.contains(name)
    };
    let is_definition = |node: &Node| node.node_type != "File" && node.node_type != "Import";
    let in_edited_file = |node: &Node| match &node.source {
        Source::CodeAnalysis { file } => {
            !edit.file_path.is_empty() && same_file(file, &edit.file_path)
        }
        _ => false,
    };

    let mut nodes: Vec<&Node> = kg
        .all_nodes()
        .filter(|n| is_definition(n) && in_edited_file(n) && mentioned(n, MIN_NAME_LEN_IN_FILE))
        .collect();
    if nodes.is_empty() {
        nodes = kg
            .all_nodes()
            .filter(|n| {
                is_definition(n)
                    && (matches!(n.source, Source::CodeAnalysis { .. })
                        || n.node_type == "Decision"
                        || n.node_type == "ErrorResolution")
                    && mentioned(n, MIN_NAME_LEN_ANY_FILE)
            })
            .collect();
    }
    sort_by_name(&mut nodes);
    nodes
}

/// Whether two paths name the same file, allowing one of them to be
/// relative to the project root: `/repo/src/a.rs` matches `./src/a.rs`.
fn same_file(a: &str, b: &str) -> bool {
    let a = a.trim_start_matches("./");
    let b = b.trim_start_matches("./");
    a == b || a.ends_with(&format!("/{b}")) || b.ends_with(&format!("/{a}"))
}

/// File an entity was extracted from, or `semantic` for recorded facts.
fn location(source: &Source) -> &str {
    match source {
        Source::CodeAnalysis { file } => file,
        _ => "semantic",
    }
}

/// Identity of a neighbour in a report: the same entity in the same file,
/// reached through the same relation in the same direction.
fn neighbor_key(n: &Neighbor) -> (&str, &str, &str, bool) {
    (
        &n.node.name,
        location(&n.node.source),
        &n.relation_type,
        n.direction == Direction::Outgoing,
    )
}

fn sort_by_name(nodes: &mut [&Node]) {
    nodes.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
}

/// Heuristic warnings based on where a neighbour lives: storage and
/// serialization code may read existing `.kg` files, and the Python
/// bindings expose types to Python.
fn detect_breaking_changes(
    source: &Source,
    name: &str,
    node_type: &str,
    warnings: &mut Vec<String>,
) {
    if let Source::CodeAnalysis { file } = source {
        let file_lower = file.to_lowercase();
        if file_lower.contains("storage") || file_lower.contains("serial") {
            let w = format!(
                "{}: field change may break deserialization of existing files",
                file
            );
            if !warnings.contains(&w) {
                warnings.push(w);
            }
        }
        if file_lower.contains("python") {
            let w = format!(
                "{}: change in {} '{}' breaks Python SDK",
                file, node_type, name
            );
            if !warnings.contains(&w) {
                warnings.push(w);
            }
        }
    }
}

/// Nodes named `entity_name`; failing that, nodes whose dotted name ends
/// in `.entity_name` (fields and methods); failing that, the fuzzy
/// [`KnowledgeGraph::lookup`]. Sorted by name, so reports are stable.
fn resolve_matching_nodes<'a>(kg: &'a KnowledgeGraph, entity_name: &str) -> Vec<&'a Node> {
    let mut exact: Vec<&Node> = kg
        .all_nodes()
        .filter(|n| n.name == entity_name && n.node_type != "File" && n.node_type != "Import")
        .collect();
    if !exact.is_empty() {
        sort_by_name(&mut exact);
        return exact;
    }

    let suffix = format!(".{}", entity_name);
    let mut by_suffix: Vec<&Node> = kg
        .all_nodes()
        .filter(|n| n.name.ends_with(&suffix) && n.node_type != "Import")
        .collect();
    if !by_suffix.is_empty() {
        sort_by_name(&mut by_suffix);
        return by_suffix;
    }

    kg.lookup(entity_name).into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::KnowledgeGraph;
    use crate::model::*;

    fn make_code_kg() -> KnowledgeGraph {
        let mut kg = KnowledgeGraph::new();

        kg.add_node(Node::new(
            1,
            "confidence".into(),
            "Field".into(),
            "pub confidence: f32".into(),
            1.0,
            Source::CodeAnalysis {
                file: "src/model.rs".into(),
            },
        ))
        .unwrap();

        kg.add_node(Node::new(
            2,
            "relevance".into(),
            "Function".into(),
            "fn relevance() -> f64".into(),
            1.0,
            Source::CodeAnalysis {
                file: "src/graph.rs".into(),
            },
        ))
        .unwrap();

        kg.add_node(Node::new(
            3,
            "merge_nodes".into(),
            "Function".into(),
            "fn merge_nodes()".into(),
            1.0,
            Source::CodeAnalysis {
                file: "src/resolver.rs".into(),
            },
        ))
        .unwrap();

        kg.add_node(Node::new(
            4,
            "py_confidence".into(),
            "Method".into(),
            "Python SDK confidence property".into(),
            1.0,
            Source::CodeAnalysis {
                file: "src/python.rs".into(),
            },
        ))
        .unwrap();

        kg.add_node(Node::new(
            5,
            "save_node".into(),
            "Function".into(),
            "fn save_node() serializes to .kg".into(),
            1.0,
            Source::CodeAnalysis {
                file: "src/storage.rs".into(),
            },
        ))
        .unwrap();

        // Add edges: relevance reads confidence, merge_nodes reads confidence
        let e1 = Edge::new(1, 2, 1, "reads".into(), 1.0, Source::Inferred);
        kg.add_edge(e1).unwrap();
        let e2 = Edge::new(2, 3, 1, "reads".into(), 1.0, Source::Inferred);
        kg.add_edge(e2).unwrap();
        // py_confidence exposes confidence
        let e3 = Edge::new(3, 4, 1, "exposes".into(), 1.0, Source::Inferred);
        kg.add_edge(e3).unwrap();
        // save_node serializes confidence
        let e4 = Edge::new(4, 5, 1, "serializes".into(), 1.0, Source::Inferred);
        kg.add_edge(e4).unwrap();

        kg
    }

    #[test]
    fn test_impact_finds_references() {
        let kg = make_code_kg();
        let report = impact_analysis(&kg, "confidence", 1);
        assert!(report.contains("relevance"));
        assert!(report.contains("merge_nodes"));
        assert!(report.contains("References"));
    }

    #[test]
    fn test_impact_detects_breaking_changes() {
        let kg = make_code_kg();
        let report = impact_analysis(&kg, "confidence", 1);
        assert!(report.contains("python") || report.contains("Python"));
        assert!(report.contains("storage") || report.contains("serializ"));
    }

    #[test]
    fn test_impact_depth_2() {
        let mut kg = KnowledgeGraph::new();

        // A -> B -> C chain
        kg.add_node(Node::new(
            1,
            "field_a".into(),
            "Field".into(),
            "field a".into(),
            1.0,
            Source::CodeAnalysis {
                file: "src/a.rs".into(),
            },
        ))
        .unwrap();
        kg.add_node(Node::new(
            2,
            "func_b".into(),
            "Function".into(),
            "reads field_a".into(),
            1.0,
            Source::CodeAnalysis {
                file: "src/b.rs".into(),
            },
        ))
        .unwrap();
        kg.add_node(Node::new(
            3,
            "func_c".into(),
            "Function".into(),
            "calls func_b".into(),
            1.0,
            Source::CodeAnalysis {
                file: "src/c.rs".into(),
            },
        ))
        .unwrap();

        // B reads A, C calls B
        let e1 = Edge::new(1, 2, 1, "reads".into(), 1.0, Source::Inferred);
        kg.add_edge(e1).unwrap();
        let e2 = Edge::new(2, 3, 2, "calls".into(), 1.0, Source::Inferred);
        kg.add_edge(e2).unwrap();

        let report = impact_analysis(&kg, "field_a", 2);
        // Direct: func_b reads field_a
        assert!(report.contains("func_b"));
        // Indirect: func_c calls func_b
        assert!(report.contains("Indirect"));
        assert!(report.contains("func_c"));
    }

    #[test]
    fn test_impact_unknown_entity() {
        let kg = make_code_kg();
        let report = impact_analysis(&kg, "nonexistent_thing", 1);
        assert!(report.contains("No entity found"));
    }

    #[test]
    fn test_impact_no_references() {
        let mut kg = KnowledgeGraph::new();
        kg.add_node(Node::new(
            1,
            "isolated".into(),
            "Function".into(),
            "fn isolated()".into(),
            1.0,
            Source::CodeAnalysis {
                file: "src/test.rs".into(),
            },
        ))
        .unwrap();

        let report = impact_analysis(&kg, "isolated", 1);
        assert!(report.contains("No references found"));
    }

    #[test]
    fn test_impact_lists_each_neighbor_once() {
        // Two entities named `T` in different files; `caller` uses both.
        let mut kg = KnowledgeGraph::new();
        let file = |path: &str| Source::CodeAnalysis { file: path.into() };
        let t1 = kg
            .add_node(Node::new(
                0,
                "T".into(),
                "Struct".into(),
                String::new(),
                1.0,
                file("a.rs"),
            ))
            .unwrap();
        let t2 = kg
            .add_node(Node::new(
                0,
                "T".into(),
                "Struct".into(),
                String::new(),
                1.0,
                file("b.rs"),
            ))
            .unwrap();
        let caller = kg
            .add_node(Node::new(
                0,
                "caller".into(),
                "Function".into(),
                String::new(),
                1.0,
                file("c.rs"),
            ))
            .unwrap();
        for (to, relation) in [(t1, "calls"), (t1, "reads"), (t2, "calls")] {
            kg.add_edge(Edge::new(0, caller, to, relation.into(), 1.0, file("c.rs")))
                .unwrap();
        }

        let report = impact_analysis(&kg, "T", 1);
        assert!(report.contains("**References (2):**"), "{report}");
        assert_eq!(report.matches("**caller** (calls)").count(), 1, "{report}");
        assert_eq!(report.matches("**caller** (reads)").count(), 1, "{report}");
    }

    // ── impact_for_edit ─────────────────────────

    /// Index Rust sources with reference resolution, in order.
    fn rust_graph(files: &[(&str, &str)]) -> KnowledgeGraph {
        let mut kg = KnowledgeGraph::new();
        for (path, source) in files {
            kg.reindex_file_with_references(path, source);
        }
        kg
    }

    fn edit(file_path: &str, old_string: &str) -> String {
        serde_json::json!({
            "tool_name": "Edit",
            "tool_input": {"file_path": file_path, "old_string": old_string, "new_string": "x"}
        })
        .to_string()
    }

    /// The report inside a PreToolUse response.
    fn context(output: &str) -> String {
        let json: serde_json::Value = serde_json::from_str(output)
            .unwrap_or_else(|e| panic!("invalid hook output {output:?}: {e}"));
        assert_eq!(json["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        assert_eq!(json["hookSpecificOutput"]["permissionDecision"], "allow");
        json["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string()
    }

    const MODEL: &str = "pub struct Node { pub confidence: f32 }";

    #[test]
    fn edit_report_lists_references_to_the_edited_entity() {
        let kg = rust_graph(&[
            ("src/model.rs", MODEL),
            ("src/graph.rs", "fn r(n: Node) { let c = n.confidence; }"),
        ]);
        let output = impact_for_edit(&kg, &edit("src/model.rs", "pub confidence: f32"));
        assert_eq!(
            context(&output),
            "⚠️ IMPACT: Node.confidence\n\
             REFERENCES: 1 in 1 files\n\
             PATTERNS:\n  \
             1x reads .Node.confidence — src/graph.rs\n"
        );
    }

    #[test]
    fn edit_report_groups_references_by_pattern() {
        let kg = rust_graph(&[
            ("src/chunker.rs", "pub fn chunk_text(t: &str) {}"),
            ("src/a.rs", "fn a() { chunk_text(\"x\"); }"),
            ("src/b.rs", "fn b() { chunk_text(\"y\"); }"),
            ("src/c.rs", "fn c() { chunk_text(\"z\"); }"),
        ]);
        let output = impact_for_edit(&kg, &edit("src/chunker.rs", "pub fn chunk_text"));
        assert_eq!(
            context(&output),
            "⚠️ IMPACT: chunk_text\n\
             REFERENCES: 3 in 3 files\n\
             PATTERNS:\n  \
             3x calls chunk_text — src/a.rs, src/b.rs, src/c.rs\n"
        );
    }

    #[test]
    fn edit_report_matches_absolute_paths_and_bare_tool_input() {
        let kg = rust_graph(&[
            ("src/model.rs", MODEL),
            ("src/graph.rs", "fn r(n: Node) {}"),
        ]);
        let absolute = impact_for_edit(
            &kg,
            &edit("/home/me/project/src/model.rs", "pub struct Node"),
        );
        assert!(context(&absolute).starts_with("⚠️ IMPACT: Node\n"));

        let bare = r#"{"file_path": "./src/model.rs", "old_string": "pub struct Node"}"#;
        assert_eq!(impact_for_edit(&kg, bare), absolute);

        // A file that only shares a suffix is a different file.
        assert_eq!(
            impact_for_edit(&kg, &edit("/x/mysrc/model.rs", "pub struct Node")),
            ""
        );
    }

    #[test]
    fn edit_report_is_empty_when_nothing_depends_on_the_edit() {
        let kg = rust_graph(&[("src/chunker.rs", "fn internal() { let x = 1; }")]);
        assert_eq!(
            impact_for_edit(&kg, &edit("src/chunker.rs", "let x = 1;")),
            ""
        );
        assert_eq!(impact_for_edit(&kg, &edit("src/chunker.rs", "")), "");
        assert_eq!(impact_for_edit(&kg, "not json"), "");
    }

    #[test]
    fn edit_report_is_stable_when_names_repeat() {
        // Every graph gets a new hash seed, so iteration order varies.
        for _ in 0..10 {
            let mut kg = rust_graph(&[
                ("src/chunker.rs", "pub fn chunk_text(t: &str) {}"),
                ("src/a.rs", "fn a() { chunk_text(\"x\"); }"),
                ("src/b.rs", "fn b() { chunk_text(\"y\"); }"),
                ("src/c.rs", "fn c() { chunk_text(\"z\"); }"),
            ]);
            // A second `chunk_text` in the edited file, without references,
            // like those an earlier PostToolUse hook recorded under the
            // file's absolute path.
            kg.add_node(Node::new(
                0,
                "chunk_text".into(),
                "Function".into(),
                "pub fn chunk_text(t: &str) {}".into(),
                1.0,
                Source::CodeAnalysis {
                    file: "/repo/src/chunker.rs".into(),
                },
            ))
            .unwrap();

            let output = impact_for_edit(&kg, &edit("/repo/src/chunker.rs", "pub fn chunk_text"));
            assert_eq!(
                context(&output),
                "⚠️ IMPACT: chunk_text\n\
                 REFERENCES: 3 in 3 files\n\
                 PATTERNS:\n  \
                 3x calls chunk_text — src/a.rs, src/b.rs, src/c.rs\n"
            );
        }
    }

    #[test]
    fn edit_report_only_counts_the_entity_in_the_edited_file() {
        for _ in 0..10 {
            // `user.rs` resolves `connect` to the first definition, in a.rs.
            let kg = rust_graph(&[
                ("src/a.rs", "pub fn connect() {}"),
                ("src/b.rs", "pub fn connect() {}"),
                ("src/user.rs", "fn u() { connect(); }"),
            ]);
            let edited_a = impact_for_edit(&kg, &edit("src/a.rs", "pub fn connect"));
            assert!(
                context(&edited_a).contains("1x calls connect — src/user.rs"),
                "{edited_a}"
            );
            assert_eq!(
                impact_for_edit(&kg, &edit("src/b.rs", "pub fn connect")),
                ""
            );
        }
    }
}
