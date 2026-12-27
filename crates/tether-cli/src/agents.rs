//! `tether agents` and `tether launch`: the `[[agent]]` tables of a policy
//! file, and starting the program one of them names as a new run.
//!
//! A table is `tether run --endpoint` with its flags written down, so that
//! a launch has nothing to say but a name and a task. The daemon starts the
//! program; this asks it to, with the operator credential beside its socket.

use std::path::Path;

use anyhow::Context;
use tether_policy::PolicyConfig;
use tetherd::proto::LaunchRequest;

fn tables(config: &Path) -> anyhow::Result<PolicyConfig> {
    let text =
        std::fs::read_to_string(config).with_context(|| format!("reading {}", config.display()))?;
    // The error names its own cause; said once.
    PolicyConfig::from_toml(&text).map_err(|e| anyhow::anyhow!("{}: {e}", config.display()))
}

/// One argument as a shell would need it written, for reading only: the
/// program is never started through a shell.
fn shown(arg: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./=:,@%+".contains(c);
    if !arg.is_empty() && arg.chars().all(plain) {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

/// Print the agents `config` has, one to a line with what a launch of each
/// would run. `Ok(false)` when it has none.
pub(crate) fn list(config: &Path) -> anyhow::Result<bool> {
    let agents = tables(config)?.agents;
    if agents.is_empty() {
        println!(
            "{} has no [[agent]] table. Add one with a `name` and a `command` to launch it \
             by name",
            config.display()
        );
        return Ok(false);
    }
    let width = agents.iter().map(|a| a.name.len()).max().unwrap_or(0);
    for agent in &agents {
        let mut line: Vec<String> = vec![shown(&agent.command)];
        line.extend(agent.args.iter().map(|arg| shown(arg)));
        let mut notes = vec![format!("provider {}", agent.provider)];
        if let Some(policy) = &agent.policy {
            notes.push(format!("policy {policy}"));
        }
        if let Some(cwd) = &agent.cwd {
            notes.push(format!("in {cwd}"));
        }
        if !agent.reports_tools {
            notes.push("model calls only".to_owned());
        }
        if agent.steerable {
            notes.push("steerable".to_owned());
        }
        println!(
            "{:width$}  {}  ({})",
            agent.name,
            line.join(" "),
            notes.join(", ")
        );
    }
    Ok(true)
}

/// Ask the daemon in `dir` to launch `name` from `config` with `task`,
/// starting the daemon if none is serving. `Ok(false)` is a launch that
/// policy refused: the run is in the trace, finished, with nothing started.
pub(crate) async fn launch(
    config: &Path,
    name: &str,
    task: String,
    dir: &Path,
) -> anyhow::Result<bool> {
    // Read here first, so a file that is wrong is said to be wrong before
    // a daemon is started for it.
    tables(config)?;
    let config = config
        .canonicalize()
        .with_context(|| format!("{}", config.display()))?;
    let (dir, socket) = crate::run::daemon_up(dir).await?;
    let mut daemon = tetherd::connect(&socket).await?;
    let request = LaunchRequest {
        config_path: config.to_string_lossy().into_owned(),
        name: name.to_owned(),
        task,
        dir: dir.to_string_lossy().into_owned(),
        ..Default::default()
    };
    // A daemon started a moment ago answers on its socket just before it
    // has written its credential, and until it has, the file may be absent
    // or one a daemon before it left behind.
    let file = dir.join(tetherd::OPERATOR_FILE);
    let started = std::time::Instant::now();
    let result = loop {
        let waited = started.elapsed() > std::time::Duration::from_secs(5);
        let operator = match std::fs::read_to_string(&file) {
            Ok(operator) => operator,
            Err(e) if waited => {
                return Err(e).with_context(|| {
                    format!("reading the operator credential {}", file.display())
                });
            }
            Err(_) => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                continue;
            }
        };
        let asked = tetherd::as_operator(request.clone(), operator.trim());
        match daemon.launch(asked).await {
            Ok(result) => break result.into_inner(),
            Err(status) if status.code() == tonic::Code::Unauthenticated && !waited => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(status) => anyhow::bail!("{}", status.message()),
        }
    };
    let run = result.run.unwrap_or_default();
    let rule = match result.rule.as_str() {
        "" => "no rule".to_owned(),
        rule => format!("rule {rule}"),
    };
    if result.launched {
        println!(
            "{}: {name} launched (seq {}, {rule}). Recording to {}",
            run.run_id, result.seq, run.trace_path
        );
        println!(
            "What the program prints is in {}",
            Path::new(&run.trace_path).with_extension("log").display()
        );
    } else {
        println!(
            "{}: the launch of {name} was refused: {} (seq {}, {rule}). Nothing was started; \
             see {}",
            run.run_id, result.reason, result.seq, run.trace_path
        );
    }
    Ok(result.launched)
}
