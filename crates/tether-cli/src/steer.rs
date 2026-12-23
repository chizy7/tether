//! `tether steer`: post a note to the agent of a run that is going.
//!
//! The run is held by a daemon, and the note is the daemon's to record:
//! this asks it to, with the operator credential the daemon left beside its
//! socket. Whoever can read that file is this user. The run's agent is not
//! given it, and reads its notes without being able to write one.

use std::path::Path;

use anyhow::Context;
use tetherd::proto::steer_result::Outcome;
use tetherd::proto::SteerRequest;

/// Ask the daemon in `dir` to post `text` to `run`. `Ok(false)` is a note
/// that policy refused: it was posted, and the trace has it and the no.
pub(crate) async fn steer(dir: &Path, run: &str, text: String) -> anyhow::Result<bool> {
    let socket = dir.join("tetherd.sock");
    let no_daemon = || {
        format!(
            "no daemon is serving {}. A note is for a run that is going, held by a \
             daemon; --dir is the one the run was started with",
            socket.display()
        )
    };
    let mut daemon = tetherd::connect(&socket).await.with_context(no_daemon)?;
    let file = dir.join(tetherd::OPERATOR_FILE);
    let operator = std::fs::read_to_string(&file)
        .with_context(|| format!("reading the operator credential {}", file.display()))?;
    let request = SteerRequest {
        run_id: run.to_owned(),
        text,
        ..Default::default()
    };
    let result = daemon
        .steer(tetherd::as_operator(request, &operator))
        .await
        .map_err(|status| anyhow::anyhow!("{}", status.message()))?
        .into_inner();
    let rule = match result.rule.as_str() {
        "" => "no rule".to_owned(),
        rule => format!("rule {rule}"),
    };
    let posted = result.outcome == Outcome::Posted as i32;
    if posted {
        println!(
            "{run}: note {} posted (seq {}, {rule}). The agent has it when it next asks for \
             its notes",
            result.id, result.seq
        );
    } else {
        println!(
            "{run}: the note was refused: {} (seq {}, {rule})",
            result.reason, result.seq
        );
    }
    Ok(posted)
}
