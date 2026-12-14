//! Consistency checks for the Claude Code plugin in `plugin/`: every
//! `chartcode` command it runs must exist, and its manifests must agree
//! with the crate version.

use chartcode::graph::KnowledgeGraph;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_path(relative: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative)
}

/// Subcommands listed by `chartcode help`.
fn cli_commands() -> BTreeSet<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_chartcode"))
        .arg("help")
        .output()
        .unwrap();
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("  "))
        .filter_map(|line| line.split_whitespace().next())
        .map(str::to_string)
        .collect()
}

/// The word after each `chartcode` (or `.../bin/chartcode`) token in `text`.
fn invoked_subcommands(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in text.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        for pair in tokens.windows(2) {
            let program = pair[0].trim_matches(|c| matches!(c, '"' | '\'' | '`' | '(' | '\\'));
            let argument = pair[1].trim_matches(|c| matches!(c, '"' | '\'' | '`'));
            let is_subcommand = !argument.is_empty()
                && argument.chars().all(|c| c.is_ascii_lowercase() || c == '-');
            if (program == "chartcode" || program.ends_with("/chartcode")) && is_subcommand {
                found.push(argument.to_string());
            }
        }
    }
    found
}

/// Shell commands of the plugin: hook commands, scripts, and the code
/// spans of skills and agent prompts.
fn plugin_shell_snippets() -> Vec<(PathBuf, String)> {
    let mut snippets = Vec::new();

    let hooks: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(repo_path("plugin/hooks/hooks.json")).unwrap())
            .unwrap();
    for event in hooks["hooks"].as_object().unwrap().values() {
        for matcher in event.as_array().unwrap() {
            for hook in matcher["hooks"].as_array().unwrap() {
                let command = hook["command"].as_str().unwrap().to_string();
                snippets.push((repo_path("plugin/hooks/hooks.json"), command));
            }
        }
    }

    let mut files = Vec::new();
    collect_files(&repo_path("plugin"), &mut files);
    for path in files {
        let text = fs::read_to_string(&path).unwrap();
        match path.extension().and_then(|e| e.to_str()) {
            Some("sh") => {
                let code: Vec<&str> = text
                    .lines()
                    .filter(|line| !line.trim_start().starts_with('#'))
                    .collect();
                snippets.push((path, code.join("\n")));
            }
            Some("md") => {
                for span in markdown_code(&text) {
                    snippets.push((path.clone(), span));
                }
            }
            _ => {}
        }
    }
    snippets
}

fn collect_files(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_files(&path, files);
        } else {
            files.push(path);
        }
    }
}

/// Fenced code blocks and inline code spans of a markdown document.
fn markdown_code(text: &str) -> Vec<String> {
    let mut spans = Vec::new();
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            spans.push(line.to_string());
        } else {
            spans.extend(line.split('`').skip(1).step_by(2).map(str::to_string));
        }
    }
    spans
}

#[test]
fn plugin_only_runs_existing_cli_commands() {
    let commands = cli_commands();
    assert!(commands.contains("init"), "could not read `chartcode help`");

    let mut invoked = BTreeSet::new();
    for (path, snippet) in plugin_shell_snippets() {
        for subcommand in invoked_subcommands(&snippet) {
            assert!(
                commands.contains(&subcommand),
                "{} runs `chartcode {}`, which is not a chartcode command",
                path.display(),
                subcommand
            );
            invoked.insert(subcommand);
        }
    }
    // The hooks and the start skill depend on these.
    for expected in ["init", "impact-from-diff", "reindex", "impact", "reconcile"] {
        assert!(
            invoked.contains(expected),
            "no plugin file runs `{expected}`"
        );
    }
}

#[test]
fn hook_scripts_exist() {
    let hooks = fs::read_to_string(repo_path("plugin/hooks/hooks.json")).unwrap();
    for script in hooks
        .split("${CLAUDE_PLUGIN_ROOT}/")
        .skip(1)
        .filter_map(|rest| rest.split(['"', '\\', ' ']).next())
    {
        assert!(
            repo_path("plugin").join(script).is_file(),
            "hooks.json runs missing script {script}"
        );
    }
}

#[test]
fn manifests_match_the_crate_version() {
    let version = env!("CARGO_PKG_VERSION");
    let read_json = |path: &str| -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(repo_path(path)).unwrap()).unwrap()
    };

    let plugin = read_json("plugin/.claude-plugin/plugin.json");
    assert_eq!(plugin["name"], "chartcode");
    assert_eq!(plugin["version"], version);

    let marketplace = read_json(".claude-plugin/marketplace.json");
    assert_eq!(marketplace["version"], version);
    let entry = &marketplace["plugins"][0];
    assert_eq!(entry["name"], "chartcode");
    assert_eq!(entry["version"], version);
    let source = entry["source"].as_str().unwrap();
    assert!(
        repo_path(source)
            .join(".claude-plugin/plugin.json")
            .is_file(),
        "marketplace source {source} is not a plugin directory"
    );
}

#[test]
fn generated_rules_point_to_chartcode_commands() {
    let mut kg = KnowledgeGraph::new();
    kg.reindex_file_with_references(
        "src/model.rs",
        "pub struct Node { pub id: u64, pub name: String, pub tier: u8, pub confidence: f32 }",
    );
    kg.reindex_file_with_references("src/graph.rs", "fn r(n: &Node) { let _ = n.id; }");

    let dir = tempfile::tempdir().unwrap();
    let rules_dir = dir.path().join(".claude").join("rules");
    chartcode::sync_rules::sync_rules(&kg, &rules_dir);

    let commands = cli_commands();
    for rule in ["project-map.md", "decisions.md", "src-model-rs.md"] {
        let text = fs::read_to_string(rules_dir.join(rule)).unwrap();
        let invoked = invoked_subcommands(&text);
        if rule != "decisions.md" {
            assert!(
                !invoked.is_empty(),
                "{rule} names no chartcode command:\n{text}"
            );
        }
        for subcommand in invoked {
            assert!(
                commands.contains(&subcommand),
                "{rule} suggests unknown `chartcode {subcommand}`"
            );
        }
        for skill in skill_references(&text) {
            assert!(
                repo_path("plugin/skills").join(&skill).is_dir(),
                "{rule} points to missing skill /chartcode:{skill}"
            );
        }
    }
}

/// Skill directories named by `/chartcode:<name>` references in `text`.
fn skill_references(text: &str) -> Vec<String> {
    text.split("/chartcode:")
        .skip(1)
        .map(|rest| {
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_lowercase() || *c == '-')
                .collect();
            format!("chartcode-{name}")
        })
        .collect()
}

#[test]
fn plugin_only_points_to_existing_skills() {
    let mut files = Vec::new();
    collect_files(&repo_path("plugin"), &mut files);
    for path in files {
        let text = fs::read_to_string(&path).unwrap();
        for skill in skill_references(&text) {
            assert!(
                repo_path("plugin/skills").join(&skill).is_dir(),
                "{} points to missing skill directory {skill}",
                path.display()
            );
        }
    }
}
