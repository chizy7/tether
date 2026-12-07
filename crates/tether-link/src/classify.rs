//! What a tool call does, as far as its name and arguments say.
//!
//! `summarize` and `blast` both start here, so a step titled "Edit" and an
//! ask whose blast radius says "edit" are the same reading of the same call.
//! It is a reading of names, and a tool can be named anything: nothing
//! derived from it is a reason to think a call is safe.

use serde_json::Value;
use tether_types::ToolCall;

/// The kind of work a tool call is. Ordered lightest first, so the heaviest
/// call of a step is its `max`: run over edit over an unknown tool over read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Class {
    Read,
    /// An external tool whose name says nothing this crate knows.
    Tool,
    Edit,
    Run,
}

const READ: [&str; 3] = ["read", "list", "get"];
const EDIT: [&str; 4] = ["write", "edit", "create", "delete"];

/// The tool's own name: what is left of `call.name` without the server in
/// front of it, which is there as `<server>__` when two servers have a tool
/// of the same name and as `<server>.` in a rule.
pub(crate) fn bare_name(call: &ToolCall) -> &str {
    if call.server.is_empty() {
        return &call.name;
    }
    for separator in ["__", "."] {
        let rest = call
            .name
            .strip_prefix(call.server.as_str())
            .and_then(|rest| rest.strip_prefix(separator));
        if let Some(rest) = rest {
            return rest;
        }
    }
    &call.name
}

/// True when `name` is `verb` or starts with `verb_`.
fn is_verb(name: &str, verb: &str) -> bool {
    name.strip_prefix(verb)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('_'))
}

pub(crate) fn classify(call: &ToolCall) -> Class {
    let name = bare_name(call).to_ascii_lowercase();
    if call.server == "sandbox" {
        match name.as_str() {
            "read_file" | "list_dir" => return Class::Read,
            "write_file" => return Class::Edit,
            "exec" => return Class::Run,
            _ => {}
        }
    }
    if name.starts_with("exec") || name == "bash" || is_verb(&name, "run") {
        Class::Run
    } else if EDIT.iter().any(|verb| is_verb(&name, verb)) {
        Class::Edit
    } else if READ.iter().any(|verb| is_verb(&name, verb)) {
        Class::Read
    } else {
        Class::Tool
    }
}

/// The first path among the call's arguments: `path`, or `file_path` as
/// some agents' own tools name it.
pub(crate) fn path(call: &ToolCall) -> Option<&str> {
    ["path", "file_path"]
        .iter()
        .find_map(|key| call.arguments.get(key).and_then(Value::as_str))
        .filter(|path| !path.is_empty())
}

/// The command line the call runs, word by word: `argv` as the sandbox
/// takes it, or a `command` string split on spaces. The split is for
/// showing a person the first words and is not how a shell would read it.
pub(crate) fn argv(call: &ToolCall) -> Vec<&str> {
    if let Some(argv) = call.arguments.get("argv").and_then(Value::as_array) {
        return argv.iter().filter_map(Value::as_str).collect();
    }
    call.arguments
        .get("command")
        .and_then(Value::as_str)
        .map(|command| command.split_whitespace().collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(server: &str, name: &str) -> ToolCall {
        ToolCall {
            id: "c".into(),
            name: name.into(),
            server: server.into(),
            arguments: serde_json::json!({}),
            external: server != "sandbox",
        }
    }

    #[test]
    fn the_sandbox_tools_are_known_by_name() {
        assert_eq!(classify(&call("sandbox", "read_file")), Class::Read);
        assert_eq!(classify(&call("sandbox", "list_dir")), Class::Read);
        assert_eq!(classify(&call("sandbox", "write_file")), Class::Edit);
        assert_eq!(classify(&call("sandbox", "exec")), Class::Run);
    }

    #[test]
    fn an_external_tool_is_read_by_its_verb() {
        assert_eq!(classify(&call("fs", "read_text_file")), Class::Read);
        assert_eq!(classify(&call("fs", "get_file_info")), Class::Read);
        assert_eq!(classify(&call("fs", "fs__write_file")), Class::Edit);
        assert_eq!(classify(&call("gh", "gh.create_issue")), Class::Edit);
        assert_eq!(classify(&call("ci", "run_tests")), Class::Run);
        assert_eq!(classify(&call("ci", "execute")), Class::Run);
        assert_eq!(classify(&call("fs", "search_files")), Class::Tool);
    }

    #[test]
    fn a_verb_alone_and_in_capitals_counts() {
        assert_eq!(classify(&call("agent", "Write")), Class::Edit);
        assert_eq!(classify(&call("agent", "Read")), Class::Read);
        assert_eq!(classify(&call("agent", "Bash")), Class::Run);
        assert_eq!(classify(&call("agent", "Grep")), Class::Tool);
    }

    #[test]
    fn a_verb_is_a_whole_word() {
        // `getaway` is not `get`, `reader` is not `read`.
        assert_eq!(classify(&call("x", "getaway")), Class::Tool);
        assert_eq!(classify(&call("x", "reader")), Class::Tool);
        assert_eq!(classify(&call("x", "runner")), Class::Tool);
    }

    #[test]
    fn the_heaviest_class_is_the_greatest() {
        assert!(Class::Run > Class::Edit);
        assert!(Class::Edit > Class::Tool);
        assert!(Class::Tool > Class::Read);
    }
}
