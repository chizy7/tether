//! What a tool call would touch, for the person asked to approve it.
//!
//! A [`BlastRadius`] is read off the call's name and arguments and nothing
//! else. It is a hint, and says so: `estimate` is always true. A tool can
//! be named `read_file` and delete things, and `sh -c` hides everything
//! after it. The app shows this beside the full arguments, never in place
//! of them and never as the reason a call is safe.

use tether_types::ToolCall;

use crate::classify::{argv, classify, path, Class};
use crate::remote::{BlastRadius, Reversible};

/// The most paths listed in `touches`.
const MAX_TOUCHES: usize = 8;

/// The blast radius of `call`. `can_snapshot` is whether the run's sandbox
/// can take a snapshot to go back to (`RunSummary.can_snapshot`).
pub fn blast_radius(call: &ToolCall, can_snapshot: bool) -> BlastRadius {
    let class = classify(call);
    let in_sandbox = call.server == "sandbox" && !call.external;

    let mut touches: Vec<String> = path(call).map(str::to_owned).into_iter().collect();
    if class == Class::Run {
        // The command's own arguments, less its flags: for `rm -rf build`
        // that is `build`. A guess at what a command line names.
        let named = argv(call)
            .into_iter()
            .skip(1)
            .filter(|word| !word.starts_with('-'))
            .map(str::to_owned);
        touches.extend(named);
    }
    touches.dedup();
    touches.truncate(MAX_TOUCHES);

    let reversible = match class {
        Class::Read => Reversible::Yes,
        // A snapshot holds the sandbox's files. It does not hold what a
        // tool outside the sandbox did.
        Class::Edit | Class::Run if in_sandbox && can_snapshot => Reversible::ViaSnapshot,
        Class::Edit | Class::Run => Reversible::No,
        Class::Tool => Reversible::Unknown,
    };

    let r#where = if in_sandbox {
        "sandbox".to_owned()
    } else if call.server.is_empty() {
        "outside the sandbox".to_owned()
    } else {
        format!("server {}, outside the sandbox", call.server)
    };

    BlastRadius {
        touches,
        r#where,
        reversible: reversible as i32,
        estimate: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(server: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: "c".into(),
            name: name.into(),
            server: server.into(),
            arguments,
            external: server != "sandbox",
        }
    }

    #[test]
    fn it_is_always_an_estimate() {
        let calls = [
            call("sandbox", "read_file", json!({"path": "a"})),
            call("sandbox", "exec", json!({"argv": ["rm", "-rf", "."]})),
            call("x", "whatever", json!({})),
        ];
        for call in calls {
            assert!(blast_radius(&call, true).estimate);
            assert!(blast_radius(&call, false).estimate);
        }
    }

    #[test]
    fn a_read_changes_nothing() {
        let blast = blast_radius(
            &call("sandbox", "read_file", json!({"path": "src/main.rs"})),
            false,
        );
        assert_eq!(blast.touches, ["src/main.rs"]);
        assert_eq!(blast.r#where, "sandbox");
        assert_eq!(blast.reversible, Reversible::Yes as i32);
    }

    #[test]
    fn a_sandbox_write_comes_back_only_through_a_snapshot() {
        let write = call(
            "sandbox",
            "write_file",
            json!({"path": "notes.txt", "content": "x"}),
        );
        assert_eq!(
            blast_radius(&write, true).reversible,
            Reversible::ViaSnapshot as i32
        );
        assert_eq!(
            blast_radius(&write, false).reversible,
            Reversible::No as i32
        );
    }

    #[test]
    fn a_command_touches_what_it_names_and_not_its_flags() {
        let rm = call(
            "sandbox",
            "exec",
            json!({"argv": ["rm", "-rf", "build", "target"]}),
        );
        let blast = blast_radius(&rm, true);
        assert_eq!(blast.touches, ["build", "target"]);
        assert_eq!(blast.reversible, Reversible::ViaSnapshot as i32);
    }

    #[test]
    fn a_snapshot_does_not_cover_a_tool_outside_the_sandbox() {
        let write = call("fs", "fs__write_file", json!({"path": "hello.txt"}));
        let blast = blast_radius(&write, true);
        assert_eq!(blast.r#where, "server fs, outside the sandbox");
        assert_eq!(blast.reversible, Reversible::No as i32);

        let bash = call("agent", "Bash", json!({"command": "rm -rf ./*"}));
        let blast = blast_radius(&bash, true);
        assert_eq!(blast.touches, ["./*"]);
        assert_eq!(blast.reversible, Reversible::No as i32);
    }

    #[test]
    fn a_tool_it_cannot_read_is_unknown_and_not_safe() {
        let blast = blast_radius(&call("crm", "sync_accounts", json!({})), true);
        assert!(blast.touches.is_empty());
        assert_eq!(blast.reversible, Reversible::Unknown as i32);
    }

    #[test]
    fn the_list_of_paths_is_capped() {
        let argv: Vec<String> = std::iter::once("touch".to_owned())
            .chain((0..50).map(|n| format!("f{n}")))
            .collect();
        let blast = blast_radius(&call("sandbox", "exec", json!({ "argv": argv })), false);
        assert_eq!(blast.touches.len(), MAX_TOUCHES);
    }
}
