//! One-line summaries of tool calls for UIs.

use serde_json::Value;

/// A short summary of a call's arguments: the command for `bash`, the path for file
/// tools, the pattern for searches, else compact JSON. At most `max_chars` characters.
pub fn describe_call(tool: &str, args: &Value, max_chars: usize) -> String {
    let field = |name: &str| args.get(name).and_then(Value::as_str).unwrap_or_default();
    let summary = match tool {
        "bash" | "exec_command" => format!("$ {}", field("command")),
        "write_stdin" => {
            let id = args
                .get("session_id")
                .and_then(Value::as_u64)
                .map_or_else(|| "?".to_owned(), |id| id.to_string());
            if args.get("kill").and_then(Value::as_bool).unwrap_or(false) {
                format!("session #{id} (kill)")
            } else {
                let chars = field("chars");
                if chars.is_empty() {
                    format!("session #{id} (poll)")
                } else {
                    format!("session #{id} <- {}", chars.escape_default())
                }
            }
        }
        "read" => {
            let mut text = field("path").to_owned();
            if let Some(offset) = args.get("offset").and_then(Value::as_i64) {
                text.push_str(&format!(":{offset}"));
            }
            text
        }
        "write" | "edit" | "ls" => field("path").to_owned(),
        "apply_patch" => {
            let patch = args
                .get("patch")
                .or_else(|| args.get("input"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            match crate::apply_patch::patch_paths(patch) {
                Ok(paths) if !paths.is_empty() => {
                    const MAX_SHOWN: usize = 3;
                    if paths.len() <= MAX_SHOWN {
                        paths.join(", ")
                    } else {
                        format!(
                            "{} (+{} more)",
                            paths[..MAX_SHOWN].join(", "),
                            paths.len() - MAX_SHOWN
                        )
                    }
                }
                _ => String::new(),
            }
        }
        "grep" | "find" => {
            let path = field("path");
            if path.is_empty() {
                field("pattern").to_owned()
            } else {
                format!("{} in {path}", field("pattern"))
            }
        }
        "todo" => {
            let todos = args.get("todos").and_then(Value::as_array);
            let count = todos.map_or(0, Vec::len);
            let current = todos
                .and_then(|todos| todos.iter().find(|item| item["status"] == "in_progress"))
                .and_then(|item| item["content"].as_str());
            match current {
                Some(current) => format!("{count} tasks · {current}"),
                None => format!("{count} tasks"),
            }
        }
        "ask" => args
            .get("questions")
            .and_then(Value::as_array)
            .and_then(|questions| questions.first())
            .and_then(|question| question["question"].as_str())
            .unwrap_or_default()
            .to_owned(),
        "subagent" | "spawn_agent" => field("task").to_owned(),
        "send_agent_input" => {
            let id = field("agent_id");
            let message = field("message");
            let prefix = if args.get("interrupt").and_then(Value::as_bool) == Some(true) {
                "interrupt "
            } else {
                ""
            };
            match (id.is_empty(), message.is_empty()) {
                (false, false) => format!("{prefix}{id}: {message}"),
                (false, true) => format!("{prefix}{id}"),
                (true, false) => format!("{prefix}{message}"),
                (true, true) => String::new(),
            }
        }
        "wait_agent" => {
            let ids = args
                .get("agent_ids")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            if args.get("wait_all").and_then(Value::as_bool) == Some(true) {
                if ids.is_empty() {
                    "all".to_owned()
                } else {
                    format!("all: {ids}")
                }
            } else {
                ids
            }
        }
        "close_agent" => field("agent_id").to_owned(),
        _ => other_tool(args),
    };
    shorten(&summary, max_chars)
}

/// A tool ZP does not know (another harness's, an MCP server's): its command, path or
/// query when it names one, else its arguments as JSON.
fn other_tool(args: &Value) -> String {
    let field = |names: &[&str]| {
        names
            .iter()
            .find_map(|name| args.get(*name).and_then(Value::as_str))
            .filter(|value| !value.is_empty())
    };
    if let Some(command) = field(&["CommandLine", "commandLine", "command", "Command"]) {
        return format!("$ {command}");
    }
    let target = field(&[
        "Path",
        "path",
        "AbsolutePath",
        "TargetFile",
        "File",
        "file",
        "SearchPath",
        "DirectoryPath",
        "Url",
        "url",
    ]);
    let query = field(&["Query", "query", "Pattern", "pattern", "SearchQuery"]);
    match (query, target) {
        (Some(query), Some(target)) => format!("{query} in {target}"),
        (Some(text), None) | (None, Some(text)) => text.to_owned(),
        (None, None) => args.to_string(),
    }
}

/// First line of `text`, cut to `max_chars` characters with `…` when shortened.
pub fn shorten(text: &str, max_chars: usize) -> String {
    let line = text.lines().next().unwrap_or_default();
    let multiline = text.lines().nth(1).is_some();
    match line.char_indices().nth(max_chars) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None if multiline => format!("{line}…"),
        None => line.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn summaries() {
        assert_eq!(
            describe_call("bash", &json!({"command": "cargo test\necho"}), 80),
            "$ cargo test…"
        );
        assert_eq!(
            describe_call("read", &json!({"path": "a.rs", "offset": 10}), 80),
            "a.rs:10"
        );
        assert_eq!(
            describe_call("grep", &json!({"pattern": "fn", "path": "src"}), 80),
            "fn in src"
        );
        assert_eq!(describe_call("edit", &json!({"path": "x"}), 80), "x");
        assert_eq!(describe_call("other", &json!({"a": 1}), 80), "{\"a\":1}");
        // Other harnesses' tools: their command, path or query.
        assert_eq!(
            describe_call("run_command", &json!({"CommandLine": "ls -la"}), 80),
            "$ ls -la"
        );
        assert_eq!(
            describe_call("read_file", &json!({"Path": "/p/a.txt"}), 80),
            "/p/a.txt"
        );
        assert_eq!(
            describe_call(
                "grep_search",
                &json!({"Query": "fn main", "SearchPath": "src"}),
                80
            ),
            "fn main in src"
        );
        assert_eq!(
            describe_call("bash", &json!({"command": "abcdef"}), 4),
            "$ ab…"
        );
        assert_eq!(
            describe_call(
                "apply_patch",
                &json!({"patch": "*** Begin Patch\n*** Add File: a.rs\n+x\n*** Update File: b.rs\n@@\n-1\n+2\n*** End Patch"}),
                80
            ),
            "a.rs, b.rs"
        );
        assert_eq!(
            describe_call(
                "apply_patch",
                &json!({"input": "*** Begin Patch\n*** Add File: a.rs\n+1\n*** Add File: b.rs\n+2\n*** Add File: c.rs\n+3\n*** Delete File: d.rs\n*** End Patch"}),
                80
            ),
            "a.rs, b.rs, c.rs (+1 more)"
        );
        assert_eq!(
            describe_call("exec_command", &json!({"command": "cargo test"}), 80),
            "$ cargo test"
        );
        assert_eq!(
            describe_call(
                "write_stdin",
                &json!({"session_id": 3, "chars": "hi\n"}),
                80
            ),
            "session #3 <- hi\\n"
        );
        assert_eq!(
            describe_call("write_stdin", &json!({"session_id": 3}), 80),
            "session #3 (poll)"
        );
        assert_eq!(
            describe_call("write_stdin", &json!({"session_id": 3, "kill": true}), 80),
            "session #3 (kill)"
        );
        assert_eq!(
            describe_call("spawn_agent", &json!({"task": "audit parser"}), 80),
            "audit parser"
        );
        assert_eq!(
            describe_call(
                "send_agent_input",
                &json!({"agent_id": "agent-1", "message": "also check tests"}),
                80
            ),
            "agent-1: also check tests"
        );
        assert_eq!(
            describe_call(
                "send_agent_input",
                &json!({"agent_id": "agent-1", "message": "stop and fix foo", "interrupt": true}),
                80
            ),
            "interrupt agent-1: stop and fix foo"
        );
        assert_eq!(
            describe_call(
                "wait_agent",
                &json!({"agent_ids": ["agent-1", "agent-2"], "wait_all": true}),
                80
            ),
            "all: agent-1, agent-2"
        );
        assert_eq!(
            describe_call("wait_agent", &json!({"agent_ids": ["agent-1"]}), 80),
            "agent-1"
        );
        assert_eq!(
            describe_call("close_agent", &json!({"agent_id": "agent-1"}), 80),
            "agent-1"
        );
    }
}
