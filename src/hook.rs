//! Claude Code hook payloads: reading an Edit/Write tool call and writing
//! the PreToolUse response.

/// The parts of an Edit/Write tool call that impact analysis looks at.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EditInput {
    pub file_path: String,
    pub old_string: String,
}

impl EditInput {
    /// Parse a PreToolUse hook payload (`{"tool_input": {...}}`) or a bare
    /// tool input object. Missing fields are empty; invalid JSON is `None`.
    pub fn parse(json: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(json).ok()?;
        let input = value.get("tool_input").unwrap_or(&value);
        let field = |name: &str| {
            input
                .get(name)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string()
        };
        Some(Self {
            file_path: field("file_path"),
            old_string: field("old_string"),
        })
    }
}

/// PreToolUse response that lets the tool call proceed and adds `context`
/// to what Claude sees before it runs.
pub fn pre_tool_use_context(context: &str) -> String {
    serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "allow",
            "additionalContext": context
        }
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hook_payload_with_nested_tool_input() {
        let payload = r#"{
            "session_id": "abc",
            "hook_event_name": "PreToolUse",
            "tool_name": "Edit",
            "tool_input": {"file_path": "/repo/src/a.rs", "old_string": "fn a()", "new_string": "fn b()"}
        }"#;
        assert_eq!(
            EditInput::parse(payload),
            Some(EditInput {
                file_path: "/repo/src/a.rs".into(),
                old_string: "fn a()".into(),
            })
        );
    }

    #[test]
    fn parses_bare_tool_input_and_tolerates_missing_fields() {
        let write_call = r#"{"file_path": "notes.md", "content": "hello"}"#;
        assert_eq!(
            EditInput::parse(write_call),
            Some(EditInput {
                file_path: "notes.md".into(),
                old_string: String::new(),
            })
        );
    }

    #[test]
    fn rejects_invalid_json() {
        assert_eq!(EditInput::parse("not json"), None);
    }

    #[test]
    fn response_allows_the_call_and_carries_the_context() {
        let response: serde_json::Value =
            serde_json::from_str(&pre_tool_use_context("3 files depend on Node")).unwrap();
        assert_eq!(
            response["hookSpecificOutput"]["hookEventName"],
            "PreToolUse"
        );
        assert_eq!(
            response["hookSpecificOutput"]["permissionDecision"],
            "allow"
        );
        assert_eq!(
            response["hookSpecificOutput"]["additionalContext"],
            "3 files depend on Node"
        );
    }
}
