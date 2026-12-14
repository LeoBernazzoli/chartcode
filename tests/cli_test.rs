//! End-to-end tests of the `chartcode` binary on a small temporary project.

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

#[test]
fn init_again_rebuilds_the_code_graph_and_keeps_decisions() {
    let dir = tempfile::tempdir().unwrap();
    write_sample_project(dir.path());
    chartcode(dir.path(), &["init"], None);
    let first = stdout(&chartcode(dir.path(), &["stats"], None));

    // Record a decision about User, then index the project again.
    let decision = r#"{
        "new_facts": [{
            "name": "Hash passwords with bcrypt",
            "type": "Decision",
            "tier": "critical",
            "definition": "User passwords are stored as bcrypt hashes"
        }],
        "relations": [{"from": "Hash passwords with bcrypt", "to": "User", "type": "affects"}]
    }"#;
    chartcode(dir.path(), &["reconcile"], Some(decision));
    chartcode(dir.path(), &["init"], None);
    let second = stdout(&chartcode(dir.path(), &["stats"], None));

    // The same code graph as before, plus the decision and its edge.
    let count = |stats: &str, label: &str| -> usize {
        stats
            .lines()
            .find_map(|line| line.trim().strip_prefix(label))
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or_else(|| panic!("no `{label}` in:\n{stats}"))
    };
    for label in ["Nodes:", "Edges:"] {
        assert_eq!(
            count(&second, label),
            count(&first, label) + 1,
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
