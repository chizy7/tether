//! `tether budget amend`: change one limit of a run that is going.
//!
//! The run is held by a daemon, and the amend is the daemon's to make: this
//! asks it to, with the operator credential the daemon left beside its
//! socket. Whoever can read that file is this user, which is who may change
//! a run's budget. The run's agent is not given it.

use std::path::Path;

use anyhow::Context;
use tetherd::proto::amend_budget_result::Outcome;
use tetherd::proto::AmendBudgetRequest;

/// Ask the daemon in `dir` to set `field` of `run` to `to`. `Ok(false)` is
/// an amend that policy refused: it was asked for, and the trace has it.
pub(crate) async fn amend(
    dir: &Path,
    run: &str,
    field: &str,
    to: f64,
    note: Option<String>,
) -> anyhow::Result<bool> {
    let socket = dir.join("tetherd.sock");
    let no_daemon = || {
        format!(
            "no daemon is serving {}. A budget is amended while a run is going, by the \
             daemon that holds it; --dir is the one the run was started with",
            socket.display()
        )
    };
    let mut daemon = tetherd::connect(&socket).await.with_context(no_daemon)?;
    let file = dir.join(tetherd::OPERATOR_FILE);
    let operator = std::fs::read_to_string(&file)
        .with_context(|| format!("reading the operator credential {}", file.display()))?;
    let request = AmendBudgetRequest {
        run_id: run.to_owned(),
        field: field.to_owned(),
        to,
        note: note.unwrap_or_default(),
        ..Default::default()
    };
    let result = daemon
        .amend_budget(tetherd::as_operator(request, &operator))
        .await
        .map_err(|status| anyhow::anyhow!("{}", status.message()))?
        .into_inner();
    let rule = match result.rule.as_str() {
        "" => "no rule".to_owned(),
        rule => format!("rule {rule}"),
    };
    let allowed = result.outcome == Outcome::Allowed as i32;
    if allowed {
        println!("{run}: {field} is now {to} (seq {}, {rule})", result.seq);
    } else {
        println!(
            "{run}: {field} was not changed: {} (seq {}, {rule})",
            result.reason, result.seq
        );
    }
    Ok(allowed)
}
