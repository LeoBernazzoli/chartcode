//! End-to-end tests of the `chartcode` binary on a small temporary project.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// A three-file Python project: `User` is defined in one file and used in two.
fn write_sample_project(root: &Path) {
    std::fs::create_dir_all(root.join("app")).unwrap();
    std::fs::write(
        root.join("app/models.py"),
        "class User:\n    def __init__(self, name):\n        self.name = name\n",
    )
    .unwrap();
    std::fs::write(
        root.join("app/auth.py"),
        "from app.models import User\n\n\ndef login(user: User) -> bool:\n    return bool(user.name)\n",
    )
    .unwrap();
    std::fs::write(
        root.join("app/routes.py"),
        "from app.models import User\nfrom app.auth import login\n\n\ndef handle(name):\n    return login(User(name))\n",
    )
    .unwrap();
}

/// Run `chartcode` in `dir` with the default graph location.
fn chartcode(dir: &Path, args: &[&str], stdin: Option<&str>) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_chartcode"))
        .current_dir(dir)
        .args(args)
        .env_remove("CHARTCODE_KG")
        .env_remove("AUTOCLAW_KG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.unwrap_or_default().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "chartcode {args:?} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn help_uses_current_names() {
    let dir = tempfile::tempdir().unwrap();
    let help = stdout(&chartcode(dir.path(), &["help"], None));

    for expected in ["chartcode", "init", "impact-from-diff", "CHARTCODE_KG"] {
        assert!(
            help.contains(expected),
            "help is missing `{expected}`:\n{help}"
        );
    }
    for legacy in [
        "autoclaw",
        "AUTOCLAW",
        "graphocode",
        "snapshot <transcript>",
    ] {
        assert!(!help.contains(legacy), "help still mentions `{legacy}`");
    }
}

#[test]
fn unknown_command_fails() {
    let dir = tempfile::tempdir().unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_chartcode"))
        .current_dir(dir.path())
        .arg("no-such-command")
        .output()
        .unwrap()
        .status;
    assert!(!status.success());
}

#[test]
fn init_builds_graph_rules_and_index_then_answers_impact_queries() {
    let dir = tempfile::tempdir().unwrap();
    write_sample_project(dir.path());

    chartcode(dir.path(), &["init"], None);
    for generated in [
        "knowledge.kg",
        "knowledge.idx",
        ".claude/rules/project-map.md",
    ] {
        assert!(
            dir.path().join(generated).exists(),
            "`init` did not write {generated}"
        );
    }

    let impact = stdout(&chartcode(dir.path(), &["impact", "User"], None));
    assert!(impact.contains("## Impact: User"), "{impact}");
    assert!(
        impact.contains("app/auth.py") && impact.contains("app/routes.py"),
        "both files that use User are listed:\n{impact}"
    );

    // What Claude Code sends to the PreToolUse hook before editing models.py.
    let payload = format!(
        r#"{{"tool_name":"Edit","tool_input":{{"file_path":"{}","old_string":"class User:","new_string":"class Account:"}}}}"#,
        dir.path().join("app/models.py").display()
    );
    let hook = stdout(&chartcode(
        dir.path(),
        &["impact-from-diff"],
        Some(&payload),
    ));
    let response: serde_json::Value = serde_json::from_str(&hook).unwrap();
    let context = response["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(context.contains("IMPACT: User"), "{context}");
    assert!(
        context.contains("auth.py") && context.contains("routes.py"),
        "{context}"
    );
}

/// `chartcode reconcile` input that records a decision about `User`.
const BCRYPT_DECISION: &str = r#"{
    "new_facts": [{
        "name": "Hash passwords with bcrypt",
        "type": "Decision",
        "tier": "critical",
        "definition": "User passwords are stored as bcrypt hashes"
    }],
    "relations": [{"from": "Hash passwords with bcrypt", "to": "User", "type": "affects"}]
}"#;

/// The number after `label` in `chartcode stats` output.
fn stat(stats: &str, label: &str) -> usize {
    stats
        .lines()
        .find_map(|line| line.trim().strip_prefix(label))
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or_else(|| panic!("no `{label}` in:\n{stats}"))
}

#[test]
fn init_again_rebuilds_the_code_graph_and_keeps_decisions() {
    let dir = tempfile::tempdir().unwrap();
    write_sample_project(dir.path());
    chartcode(dir.path(), &["init"], None);
    let first = stdout(&chartcode(dir.path(), &["stats"], None));

    // Record a decision about User, then index the project again.
    chartcode(dir.path(), &["reconcile"], Some(BCRYPT_DECISION));
    chartcode(dir.path(), &["init"], None);
    let second = stdout(&chartcode(dir.path(), &["stats"], None));

    // The same code graph as before, plus the decision and its edge.
    for label in ["Nodes:", "Edges:"] {
        assert_eq!(
            stat(&second, label),
            stat(&first, label) + 1,
            "{label}\nafter the first init:\n{first}\nafter the second:\n{second}"
        );
    }
    let impact = stdout(&chartcode(dir.path(), &["impact", "User"], None));
    assert!(
        impact.contains("**Hash passwords with bcrypt** (affects)"),
        "{impact}"
    );
}

#[test]
fn reindex_updates_the_edited_file_in_place() {
    let dir = tempfile::tempdir().unwrap();
    write_sample_project(dir.path());
    chartcode(dir.path(), &["init"], None);
    chartcode(dir.path(), &["reconcile"], Some(BCRYPT_DECISION));
    let before = stdout(&chartcode(dir.path(), &["stats"], None));

    // Claude adds a method to User. The PostToolUse hook passes the
    // absolute path; `init` recorded the path relative to the project.
    let models = dir.path().join("app/models.py");
    std::fs::write(
        &models,
        "class User:\n    def __init__(self, name):\n        self.name = name\n\n    \
         def display_name(self):\n        return self.name.title()\n",
    )
    .unwrap();
    chartcode(dir.path(), &["reindex", models.to_str().unwrap()], None);

    // One more node, the new method, and no copy of the file's nodes.
    let after = stdout(&chartcode(dir.path(), &["stats"], None));
    assert_eq!(
        stat(&after, "Nodes:"),
        stat(&before, "Nodes:") + 1,
        "before:\n{before}\nafter:\n{after}"
    );
    let export = stdout(&chartcode(dir.path(), &["export"], None));
    let graph: serde_json::Value = serde_json::from_str(&export).unwrap();
    let files: BTreeSet<&str> = graph["nodes"]
        .as_object()
        .unwrap()
        .values()
        .filter_map(|node| node["source"]["CodeAnalysis"]["file"].as_str())
        .collect();
    assert_eq!(
        files,
        BTreeSet::from(["app/auth.py", "app/models.py", "app/routes.py"])
    );

    // The other files' references to User and the decision about it stay.
    let impact = stdout(&chartcode(dir.path(), &["impact", "User"], None));
    for expected in [
        "app/auth.py",
        "app/routes.py",
        "**Hash passwords with bcrypt** (affects)",
    ] {
        assert!(impact.contains(expected), "{impact}");
    }
}

#[test]
fn reindex_leaves_alone_what_init_does_not_index() {
    let dir = tempfile::tempdir().unwrap();
    write_sample_project(dir.path());
    std::fs::write(dir.path().join("NOTES.md"), "# Notes\n").unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let outside = elsewhere.path().join("script.py");
    std::fs::write(&outside, "def main():\n    pass\n").unwrap();

    // The hook also runs in projects without a graph: none is created.
    chartcode(dir.path(), &["reindex", "app/models.py"], None);
    assert!(!dir.path().join("knowledge.kg").exists());

    // Files that `init` skips leave the graph file untouched.
    chartcode(dir.path(), &["init"], None);
    let graph = || std::fs::read(dir.path().join("knowledge.kg")).unwrap();
    let before = graph();
    for path in ["NOTES.md", outside.to_str().unwrap()] {
        chartcode(dir.path(), &["reindex", path], None);
    }
    assert!(graph() == before, "the graph was rewritten");
}

#[test]
fn impact_hook_is_silent_for_edits_without_external_references() {
    let dir = tempfile::tempdir().unwrap();
    write_sample_project(dir.path());
    chartcode(dir.path(), &["init"], None);

    let payload = r#"{"tool_input":{"file_path":"app/routes.py","old_string":"return login(User(name))","new_string":"return None"}}"#;
    let hook = chartcode(dir.path(), &["impact-from-diff"], Some(payload));
    assert!(
        hook.stdout.is_empty(),
        "unexpected hook output: {}",
        stdout(&hook)
    );
}
