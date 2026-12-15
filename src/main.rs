//! The `chartcode` command-line tool.
//!
//! Every command works on one graph file: `$CHARTCODE_KG`, or
//! `./knowledge.kg` in the project being analysed. The Claude Code plugin
//! (`plugin/`) runs `init`, `sync-rules`, `impact-from-diff` and `reindex`
//! from its skills and hooks.

use chartcode::{KnowledgeGraph, load_or_create};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::exit;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let Some(command) = args.get(1) else {
        print_usage();
        return;
    };
    let kg_path = kg_path();

    match command.as_str() {
        "stats" => cmd_stats(&kg_path),
        "topics" => cmd_topics(&kg_path),
        "explore" => {
            let name = required(&args, 2, "chartcode explore <entity_name>");
            cmd_explore(&kg_path, name);
        }
        "connect" => {
            let usage = "chartcode connect <entity_a> <entity_b>";
            let a = required(&args, 2, usage);
            let b = required(&args, 3, usage);
            cmd_connect(&kg_path, a, b);
        }
        "recent" => cmd_recent(&kg_path),
        "export" => cmd_export(&kg_path),
        "init" => cmd_init(&kg_path),
        "sync-rules" => {
            let kg = load_kg(&kg_path);
            let project_dir = flag(&args, "--project-dir")
                .map(PathBuf::from)
                .unwrap_or_else(current_dir);
            let rules_dir = project_dir.join(".claude").join("rules");
            chartcode::sync_rules::sync_rules(&kg, &rules_dir);
            eprintln!("Rules synced to {}", rules_dir.display());
        }
        "bootstrap" => {
            let config_path = flag(&args, "--config").unwrap_or("chartcode.toml");
            let config = chartcode::config::load_config(Path::new(config_path));
            let mut kg = load_kg(&kg_path);
            let report = chartcode::bootstrap::bootstrap(&mut kg, &config, &current_dir());
            save_kg(&kg, &kg_path);

            println!("Bootstrap complete:");
            println!("  Files indexed: {}", report.files_indexed);
            println!("  Code entities: {}", report.code_entities);
            println!("  Conversations found: {}", report.conversations_found);
            println!("  Document chunks: {}", report.document_chunks.len());
        }
        "accuracy-bench" => cmd_accuracy_bench(&args[2..]),
        "impact" => {
            let entity_name = required(&args, 2, "chartcode impact <entity_name> [--depth N]");
            let depth = flag_or(&args, "--depth", 1);
            let kg = load_kg(&kg_path);
            print!(
                "{}",
                chartcode::impact::impact_analysis(&kg, entity_name, depth)
            );
        }
        "build-index" => {
            let kg = load_kg(&kg_path);
            let idx_path = kg_path.with_extension("idx");
            let index = chartcode::quick_index::build(&kg);
            std::fs::write(&idx_path, &index).unwrap_or_else(|e| {
                eprintln!("Failed to write index: {}", e);
                exit(1);
            });
            eprintln!(
                "Index built: {} entries → {}",
                index.lines().count(),
                idx_path.display()
            );
        }
        "quick-impact" => cmd_quick_impact(&kg_path, &arg_or_stdin(&args, 2)),
        "impact-from-diff" => {
            let hook_payload = arg_or_stdin(&args, 2);
            let kg = load_kg(&kg_path);
            print!("{}", chartcode::impact::impact_for_edit(&kg, &hook_payload));
        }
        "reindex" => {
            let file_path = required(&args, 2, "chartcode reindex <file_path>");
            cmd_reindex(&kg_path, Path::new(file_path));
        }
        "reconcile" => {
            let mut input_json = String::new();
            if let Err(e) = std::io::stdin().read_to_string(&mut input_json) {
                eprintln!("Failed to read stdin: {}", e);
                exit(1);
            }
            let input: chartcode::reconcile::ReconcileInput = serde_json::from_str(&input_json)
                .unwrap_or_else(|e| {
                    eprintln!("Invalid JSON input: {}", e);
                    exit(1);
                });

            let mut kg = load_kg(&kg_path);
            let mut report = chartcode::reconcile::reconcile(&mut kg, &input);
            report.gc_removed = chartcode::reconcile::garbage_collect(&mut kg, 0.05, unix_now());
            save_kg(&kg, &kg_path);

            println!(
                "{}",
                serde_json::to_string(&report).expect("report serializes")
            );
        }
        "tick" => {
            let transcript = required(
                &args,
                2,
                "chartcode tick <transcript_path> [--snapshot-every N] [--threshold N] [--window N]",
            );
            let transcript_path = Path::new(transcript);
            let result = chartcode::tick::tick(
                transcript_path,
                &transcript_path.with_extension("tick"),
                flag_or(&args, "--snapshot-every", 20),
                flag_or(&args, "--threshold", 85),
                flag_or(&args, "--window", 200_000),
            );

            // Exit code 1 tells the caller that context is nearly full.
            match result.action {
                chartcode::tick::TickAction::None => {}
                chartcode::tick::TickAction::Snapshot => {
                    eprintln!("tick: snapshot triggered (counter reset)");
                }
                chartcode::tick::TickAction::Extract => {
                    eprintln!(
                        "tick: extraction triggered ({}% context used)",
                        result.used_pct
                    );
                    exit(1);
                }
            }
        }
        "monitor" => {
            let transcript = required(
                &args,
                2,
                "chartcode monitor <transcript_path> [--threshold N] [--window N]",
            );
            match chartcode::monitor::check_context_usage(
                Path::new(transcript),
                flag_or(&args, "--threshold", 85),
                flag_or(&args, "--window", 200_000),
            ) {
                Ok(result) => {
                    println!(
                        r#"{{"used_pct":{},"used_tokens":{},"window_size":{},"should_extract":{}}}"#,
                        result.used_pct,
                        result.used_tokens,
                        result.window_size,
                        result.should_extract
                    );
                    if result.should_extract {
                        exit(1);
                    }
                }
                // Never block the caller because of a monitoring error.
                Err(e) => eprintln!("Monitor error: {}", e),
            }
        }
        "file-context" => {
            let file_path = required(&args, 2, "chartcode file-context <file_path> [--budget N]");
            let kg = load_kg(&kg_path);
            let budget = flag_or(&args, "--budget", 300);
            print!(
                "{}",
                chartcode::file_context::file_context(&kg, file_path, budget)
            );
        }
        "relevant" => {
            let query = required(&args, 2, "chartcode relevant <query> [--budget N]");
            let kg = load_kg(&kg_path);
            let budget = flag_or(&args, "--budget", 500);
            print!("{}", chartcode::relevant::find_relevant(&kg, query, budget));
        }
        "context" => {
            let budget = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(2000);
            let kg = load_kg(&kg_path);
            print!(
                "{}",
                chartcode::context::generate_context(&kg, budget, unix_now())
            );
        }
        "--help" | "-h" | "help" => print_usage(),
        unknown => {
            eprintln!("Unknown command: {}", unknown);
            print_usage();
            exit(1);
        }
    }
}

fn print_usage() {
    println!(
        r#"chartcode - a code knowledge graph and impact analysis for AI coding agents

Usage: chartcode <command> [args]

Setup:
  init                           Index the project, write .claude/rules/ and the fast index
  sync-rules [--project-dir P]   Regenerate .claude/rules/ from the graph
  bootstrap [--config path]      Index the project without generating rules
  reindex <file_path>            Index one edited file again (PostToolUse hook)

Impact analysis:
  impact <entity> [--depth N]    Show all references + breaking changes
  impact-from-diff [json]        PreToolUse hook: impact of an Edit/Write call (stdin)
  build-index                    Write the fast index used by quick-impact
  quick-impact [json]            Like impact-from-diff, from the index only
  accuracy-bench [opts]          Run the accuracy benchmarks on pinned repos

Navigation:
  stats                          Show graph statistics
  topics                         Show entity names grouped by type
  explore <name>                 Explore an entity and its connections
  connect <a> <b>                Find a path between two entities
  recent                         Show recently added entities
  export                         Export the graph as JSON

Project memory (decisions and facts):
  reconcile                      Merge extracted facts (JSON on stdin) into the graph
  context [budget]               Ranked summary of the graph for re-injection
  relevant <query> [--budget N]  Facts relevant to a text query
  file-context <path> [--budget] What the graph knows about one file
  monitor <transcript> [opts]    Check context usage of a Claude Code transcript
  tick <transcript> [opts]       monitor + a periodic snapshot counter

Environment:
  CHARTCODE_KG                   Graph file (default: ./knowledge.kg)"#
    );
}

fn cmd_init(kg_path: &Path) {
    eprintln!("Chartcode: initializing project...");

    let project_path = current_dir();
    let mut kg = load_kg(kg_path);
    let (files, entities) = chartcode::bootstrap::bootstrap_code_at(&mut kg, &project_path);
    save_kg(&kg, kg_path);
    eprintln!(
        "  Indexed: {} files, {} entities, {} edges",
        files,
        entities,
        kg.stats().edge_count
    );

    let rules_dir = project_path.join(".claude").join("rules");
    chartcode::sync_rules::sync_rules(&kg, &rules_dir);
    let rule_count = std::fs::read_dir(&rules_dir)
        .map(|d| d.count())
        .unwrap_or(0);
    eprintln!("  Generated: {} rule files in .claude/rules/", rule_count);

    let stats = kg.stats();
    eprintln!();
    eprintln!("Chartcode ready:");
    eprintln!("  {} nodes, {} edges", stats.node_count, stats.edge_count);
    eprintln!("  {} path-specific rule files", rule_count);
    eprintln!();

    let index = chartcode::quick_index::build(&kg);
    // The index only speeds up `quick-impact`; failing to write it is not fatal.
    std::fs::write(kg_path.with_extension("idx"), &index).ok();
    eprintln!("  Built fast index: {} entries", index.lines().count());

    eprintln!("Open Claude Code and start working. The knowledge graph is active.");
}

/// `reindex`: index one edited file again. The PostToolUse hook runs it
/// after every Edit/Write, also in projects without a graph and on files
/// that `init` does not index, so those are skipped without an error.
fn cmd_reindex(kg_path: &Path, path: &Path) {
    if !kg_path.exists() {
        eprintln!(
            "No graph at {}, nothing to update. Run `chartcode init` first.",
            kg_path.display()
        );
        return;
    }
    let project_dir = current_dir();
    if !project_dir.join(path).is_file() {
        eprintln!("No such file: {}", path.display());
        exit(1);
    }
    let Some(file) = chartcode::bootstrap::indexed_source_path(&project_dir, path) else {
        eprintln!("Not indexed, skipped: {}", path.display());
        return;
    };
    let code = std::fs::read_to_string(project_dir.join(&file)).unwrap_or_else(|e| {
        eprintln!("Cannot read {}: {}", file, e);
        exit(1);
    });

    let mut kg = load_kg(kg_path);
    let entities = chartcode::bootstrap::reindex_file(&mut kg, &project_dir, &file, &code);
    save_kg(&kg, kg_path);
    eprintln!("Reindexed {}: {} entities", file, entities);
}

/// `quick-impact`: impact check from the prebuilt index, without loading the graph.
fn cmd_quick_impact(kg_path: &Path, tool_input: &str) {
    let Some(edit) = chartcode::hook::EditInput::parse(tool_input) else {
        return;
    };
    if edit.old_string.is_empty() {
        return;
    }
    let Ok(index) = std::fs::read_to_string(kg_path.with_extension("idx")) else {
        eprintln!("No index file. Run: chartcode build-index");
        return;
    };
    let report = chartcode::quick_index::lookup(&index, &edit.old_string);
    if !report.is_empty() {
        print!("{}", chartcode::hook::pre_tool_use_context(&report));
    }
}

fn cmd_stats(path: &Path) {
    let kg = load_kg(path);
    let stats = kg.stats();
    println!("Knowledge Graph: {}", path.display());
    println!("  Nodes:     {}", stats.node_count);
    println!("  Edges:     {}", stats.edge_count);
    println!("  Documents: {}", stats.document_count);
    println!("  Memories:  {}", stats.memory_count);
    if !stats.node_types.is_empty() {
        println!("  Node types:");
        for (t, count) in &stats.node_types {
            println!("    {}: {}", t, count);
        }
    }
    if !stats.edge_types.is_empty() {
        println!("  Edge types:");
        for (t, count) in &stats.edge_types {
            println!("    {}: {}", t, count);
        }
    }
}

fn cmd_topics(path: &Path) {
    let kg = load_kg(path);
    let topics = kg.topics();
    if topics.is_empty() {
        println!("No topics yet. Run `chartcode init` first.");
        return;
    }
    for (type_name, entities) in &topics {
        println!("{}:", type_name);
        for name in entities.iter().take(10) {
            println!("  - {}", name);
        }
        if entities.len() > 10 {
            println!("  ... and {} more", entities.len() - 10);
        }
    }
}

fn cmd_explore(path: &Path, name: &str) {
    let kg = load_kg(path);
    let Some(result) = kg.explore(name) else {
        eprintln!("Entity '{}' not found.", name);
        exit(1);
    };

    println!("{} ({})", result.entity.name, result.entity.node_type);
    println!("  {}", result.entity.definition);
    if !result.entity.aliases.is_empty() {
        println!("  Aliases: {}", result.entity.aliases.join(", "));
    }
    println!();
    if result.relations.is_empty() {
        println!("  No connections.");
    } else {
        println!("  Connections:");
        for rel in &result.relations {
            let dir = match rel.direction {
                chartcode::graph::Direction::Outgoing => "->",
                chartcode::graph::Direction::Incoming => "<-",
            };
            println!(
                "    {} [{}] {} (confidence: {:.2})",
                dir, rel.relation_type, rel.node.name, rel.confidence
            );
        }
    }
    if !result.evidence.is_empty() {
        println!();
        println!("  Evidence:");
        for ev in &result.evidence {
            println!(
                "    - {} (p.{}): \"{}\"",
                ev.document,
                ev.page.map(|p| p.to_string()).unwrap_or_default(),
                truncate(&ev.text_snippet, 80)
            );
        }
    }
}

fn cmd_connect(path: &Path, a: &str, b: &str) {
    let kg = load_kg(path);
    let result = kg.path(a, b);
    if !result.found {
        println!("No path found between '{}' and '{}'.", a, b);
        return;
    }
    println!("Path ({} hops):", result.length);
    for (i, node) in result.nodes.iter().enumerate() {
        print!("  {}", node.name);
        if let Some(edge) = result.edges.get(i) {
            print!(" --[{}]--> ", edge.relation_type);
        }
    }
    println!();
}

fn cmd_recent(path: &Path) {
    let kg = load_kg(path);
    let recent = kg.recent(10);
    if recent.is_empty() {
        println!("No entities yet.");
        return;
    }
    println!("Recent entities:");
    for node in recent {
        println!(
            "  {} ({}) - {}",
            node.name,
            node.node_type,
            truncate(&node.definition, 60)
        );
    }
}

fn cmd_export(path: &Path) {
    let kg = load_kg(path);
    match serde_json::to_string_pretty(&kg) {
        Ok(json) => println!("{}", json),
        Err(e) => {
            eprintln!("Export failed: {}", e);
            exit(1);
        }
    }
}

/// Prints precision and recall for each benchmark case. With
/// `--min-precision` or `--min-recall`, exits 1 when a case scores lower.
fn cmd_accuracy_bench(args: &[String]) {
    const USAGE: &str = "chartcode accuracy-bench [--bench-dir DIR] [--cache-dir DIR] \
                         [--case NAME] [--min-precision P] [--min-recall R]";
    // Unlike the other commands, this one rejects unknown or incomplete
    // options: a misspelled minimum must not switch the CI check off.
    let options = parse_options(
        args,
        &[
            "--bench-dir",
            "--cache-dir",
            "--case",
            "--min-precision",
            "--min-recall",
        ],
    )
    .unwrap_or_else(|| {
        eprintln!("Usage: {}", USAGE);
        exit(1);
    });
    let min_score = |name: &str| match options.get(name) {
        None => 0.0,
        Some(value) => parse_score(value).unwrap_or_else(|| {
            eprintln!("{} must be a number from 0 to 1, not '{}'", name, value);
            exit(1);
        }),
    };
    let minimum = chartcode::accuracy::MinimumScores {
        precision: min_score("--min-precision"),
        recall: min_score("--min-recall"),
    };

    let bench_dir = options.get("--bench-dir").copied().unwrap_or("benchmarks");
    let cache_dir = options
        .get("--cache-dir")
        .copied()
        .unwrap_or(".chartcode/benchmarks/repos");
    let result = chartcode::accuracy::run_benchmark_suite(
        Path::new(bench_dir),
        Path::new(cache_dir),
        options.get("--case").copied(),
    )
    .unwrap_or_else(|e| {
        eprintln!("Accuracy benchmark failed: {}", e);
        exit(1);
    });
    println!("{}", chartcode::accuracy::format_benchmark_report(&result));

    let failures = chartcode::accuracy::check_minimum_scores(&result.cases, minimum);
    if !failures.is_empty() {
        eprintln!("Accuracy benchmark failed:");
        for failure in failures {
            eprintln!("  {}", failure);
        }
        exit(1);
    }
}

// ── Helpers ─────────────────────────────────────────────────────

/// Graph file: `$CHARTCODE_KG`, then the legacy `$AUTOCLAW_KG`, then
/// `./knowledge.kg`.
fn kg_path() -> PathBuf {
    std::env::var_os("CHARTCODE_KG")
        .or_else(|| std::env::var_os("AUTOCLAW_KG"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("./knowledge.kg"))
}

fn current_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// Positional argument `index`; prints `usage` and exits when it is missing.
fn required<'a>(args: &'a [String], index: usize, usage: &str) -> &'a str {
    args.get(index).map(String::as_str).unwrap_or_else(|| {
        eprintln!("Usage: {}", usage);
        exit(1);
    })
}

/// The value after `--name`, if present.
fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let position = args.iter().position(|a| a == name)?;
    args.get(position + 1).map(String::as_str)
}

/// The parsed value after `--name`, or `default` when missing or invalid.
fn flag_or<T: std::str::FromStr>(args: &[String], name: &str, default: T) -> T {
    flag(args, name)
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// `--name value` pairs, or `None` if an option is not in `known` or has
/// no value.
fn parse_options<'a>(args: &'a [String], known: &[&str]) -> Option<HashMap<&'a str, &'a str>> {
    let mut options = HashMap::new();
    let mut args = args.iter();
    while let Some(name) = args.next() {
        if !known.contains(&name.as_str()) {
            return None;
        }
        options.insert(name.as_str(), args.next()?.as_str());
    }
    Some(options)
}

/// A precision or recall: a number from 0 to 1.
fn parse_score(value: &str) -> Option<f64> {
    value
        .parse()
        .ok()
        .filter(|score| (0.0..=1.0).contains(score))
}

/// Positional argument `index` if given, otherwise all of stdin (hook payloads).
fn arg_or_stdin(args: &[String], index: usize) -> String {
    if let Some(arg) = args.get(index) {
        return arg.clone();
    }
    let mut input = String::new();
    // An unreadable stdin is treated like an empty payload.
    std::io::stdin().read_to_string(&mut input).ok();
    input
}

fn load_kg(path: &Path) -> KnowledgeGraph {
    load_or_create(path).unwrap_or_else(|e| {
        eprintln!("Failed to load {}: {}", path.display(), e);
        exit(1);
    })
}

fn save_kg(kg: &KnowledgeGraph, path: &Path) {
    if let Err(e) = chartcode::save(kg, path) {
        eprintln!("Failed to save: {}", e);
        exit(1);
    }
}

/// First `max` characters of `s`, with `...` appended when it was cut.
fn truncate(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((cut, _)) => format!("{}...", &s[..cut]),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn flags_are_read_after_their_name() {
        let args = args(&["chartcode", "impact", "Node", "--depth", "3"]);
        assert_eq!(flag(&args, "--depth"), Some("3"));
        assert_eq!(flag_or(&args, "--depth", 1), 3);
        assert_eq!(flag_or(&args, "--budget", 500), 500);
    }

    #[test]
    fn invalid_or_dangling_flags_fall_back_to_the_default() {
        assert_eq!(flag_or(&args(&["x", "--depth", "deep"]), "--depth", 1), 1);
        assert_eq!(flag(&args(&["x", "--depth"]), "--depth"), None);
    }

    #[test]
    fn strict_options_reject_unknown_and_dangling_names() {
        let known = ["--case", "--min-recall"];
        let valid = args(&["--case", "a", "--min-recall", "1"]);
        assert_eq!(
            parse_options(&valid, &known),
            Some(HashMap::from([("--case", "a"), ("--min-recall", "1")]))
        );
        assert_eq!(parse_options(&args(&[]), &known), Some(HashMap::new()));
        assert_eq!(parse_options(&args(&["--min-recal", "1"]), &known), None);
        assert_eq!(
            parse_options(&args(&["--case", "a", "--min-recall"]), &known),
            None
        );
    }

    #[test]
    fn scores_are_numbers_from_zero_to_one() {
        assert_eq!(parse_score("0"), Some(0.0));
        assert_eq!(parse_score("0.95"), Some(0.95));
        assert_eq!(parse_score("1"), Some(1.0));
        assert_eq!(parse_score("1.5"), None);
        assert_eq!(parse_score("-0.1"), None);
        assert_eq!(parse_score("NaN"), None);
        assert_eq!(parse_score("high"), None);
    }

    #[test]
    fn truncate_counts_characters_not_bytes() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("abcdef", 3), "abc...");
        assert_eq!(truncate("perché sì", 5), "perch...");
        // "perché" is 7 bytes: cutting at byte 6 would split the "é" and panic.
        assert_eq!(truncate("perché", 6), "perché");
    }
}
