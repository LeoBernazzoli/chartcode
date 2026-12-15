//! Compact impact reports: references grouped by how they use an entity.

use crate::treesitter::{CodeReference, RefType};
use std::collections::{BTreeMap, BTreeSet};

/// Most files listed in full for one pattern; longer lists are shortened.
const MAX_LISTED_FILES: usize = 5;

/// References that use an entity the same way, e.g. `reads .confidence`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferencePattern {
    pub pattern: String,
    /// Number of references.
    pub count: usize,
    /// Distinct files the references come from, sorted.
    pub files: Vec<String>,
}

/// Group references by kind of use and target, most frequent first, so
/// that thousands of references fit in a few lines.
pub fn group_by_pattern(refs: &[CodeReference]) -> Vec<ReferencePattern> {
    let mut groups: BTreeMap<String, (usize, BTreeSet<&str>)> = BTreeMap::new();
    for r in refs {
        let key = match r.ref_type {
            RefType::Calls => format!("calls {}", r.target_name),
            RefType::MethodCall => format!("calls .{}()", r.target_name),
            RefType::ReadsField => format!("reads .{}", r.target_name),
            RefType::WritesField => format!("writes .{}", r.target_name),
            RefType::UsesType => format!("uses type {}", r.target_name),
        };
        let (count, files) = groups.entry(key).or_default();
        *count += 1;
        files.insert(&r.source_file);
    }

    let mut patterns: Vec<ReferencePattern> = groups
        .into_iter()
        .map(|(pattern, (count, files))| ReferencePattern {
            pattern,
            count,
            files: files.into_iter().map(String::from).collect(),
        })
        .collect();
    // Stable sort: equal counts keep the alphabetical order of the map.
    patterns.sort_by_key(|p| std::cmp::Reverse(p.count));
    patterns
}

/// Format the report the PreToolUse hook shows before an edit:
///
/// ```text
/// ⚠️ IMPACT: chunk_text
/// REFERENCES: 3 in 2 files
/// PATTERNS:
///   3x calls chunk_text — src/a.rs, src/b.rs
/// ```
///
/// Returns an empty string when there are no references.
pub fn format_impact_report(entity: &str, refs: &[CodeReference]) -> String {
    let patterns = group_by_pattern(refs);
    if patterns.is_empty() {
        return String::new();
    }

    let files: BTreeSet<&str> = refs.iter().map(|r| r.source_file.as_str()).collect();
    let mut output = format!(
        "⚠️ IMPACT: {}\nREFERENCES: {} in {} files\nPATTERNS:\n",
        entity,
        refs.len(),
        files.len()
    );
    for p in &patterns {
        let listed = if p.files.len() <= MAX_LISTED_FILES {
            p.files.join(", ")
        } else {
            format!("{} +{}", p.files[..3].join(", "), p.files.len() - 3)
        };
        output.push_str(&format!("  {}x {} — {}\n", p.count, p.pattern, listed));
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_ref(file: &str, target: &str, rt: RefType) -> CodeReference {
        CodeReference {
            source_file: file.into(),
            source_line: 1,
            target_name: target.into(),
            ref_type: rt,
            receiver_classes: Vec::new(),
        }
    }

    #[test]
    fn test_group_same_type() {
        let refs = vec![
            make_ref("a.rs", "chunk_text", RefType::Calls),
            make_ref("b.rs", "chunk_text", RefType::Calls),
            make_ref("c.rs", "chunk_text", RefType::Calls),
        ];
        let patterns = group_by_pattern(&refs);
        assert_eq!(
            patterns,
            [ReferencePattern {
                pattern: "calls chunk_text".into(),
                count: 3,
                files: vec!["a.rs".into(), "b.rs".into(), "c.rs".into()],
            }]
        );
    }

    #[test]
    fn test_group_read_write_separately() {
        let refs = vec![
            make_ref("a.rs", "confidence", RefType::ReadsField),
            make_ref("b.rs", "confidence", RefType::ReadsField),
            make_ref("c.rs", "confidence", RefType::WritesField),
        ];
        let patterns = group_by_pattern(&refs);
        let summary: Vec<(&str, usize)> = patterns
            .iter()
            .map(|p| (p.pattern.as_str(), p.count))
            .collect();
        assert_eq!(
            summary,
            [("reads .confidence", 2), ("writes .confidence", 1)]
        );
    }

    #[test]
    fn test_group_empty() {
        assert!(group_by_pattern(&[]).is_empty());
        assert_eq!(format_impact_report("anything", &[]), "");
    }

    #[test]
    fn test_sorted_by_count_then_pattern() {
        let refs = vec![
            make_ref("a.rs", "func", RefType::Calls),
            make_ref("b.rs", "zeta", RefType::Calls),
            make_ref("b.rs", "field", RefType::ReadsField),
            make_ref("c.rs", "field", RefType::ReadsField),
            make_ref("d.rs", "field", RefType::ReadsField),
        ];
        let order: Vec<String> = group_by_pattern(&refs)
            .into_iter()
            .map(|p| p.pattern)
            .collect();
        assert_eq!(order, ["reads .field", "calls func", "calls zeta"]);
    }

    #[test]
    fn test_deduplicates_files() {
        let refs = vec![
            make_ref("a.rs", "func", RefType::Calls),
            make_ref("a.rs", "func", RefType::Calls), // same file, 2 calls
        ];
        let patterns = group_by_pattern(&refs);
        assert_eq!(patterns[0].count, 2);
        assert_eq!(patterns[0].files, ["a.rs"]);
    }

    #[test]
    fn test_format_report_counts_distinct_files_across_patterns() {
        // a.rs both reads and writes the field: 3 references in 2 files.
        let refs = vec![
            make_ref("src/a.rs", "Node.confidence", RefType::ReadsField),
            make_ref("src/b.rs", "Node.confidence", RefType::ReadsField),
            make_ref("src/a.rs", "Node.confidence", RefType::WritesField),
        ];
        assert_eq!(
            format_impact_report("Node.confidence", &refs),
            "⚠️ IMPACT: Node.confidence\n\
             REFERENCES: 3 in 2 files\n\
             PATTERNS:\n  \
             2x reads .Node.confidence — src/a.rs, src/b.rs\n  \
             1x writes .Node.confidence — src/a.rs\n"
        );
    }

    #[test]
    fn test_format_report_shortens_long_file_lists() {
        let refs: Vec<CodeReference> = (0..12)
            .map(|i| make_ref(&format!("f{i:02}.rs"), "chunk_text", RefType::Calls))
            .collect();
        let report = format_impact_report("chunk_text", &refs);
        assert!(report.contains("REFERENCES: 12 in 12 files"), "{report}");
        assert!(
            report.contains("12x calls chunk_text — f00.rs, f01.rs, f02.rs +9"),
            "{report}"
        );
    }
}
