//! `tether run`: run a scripted agent under a policy.
//!
//! Until the SDK boundary lands in v0.3 there is no way for an outside agent
//! to talk to Tether, so this runs a script: a task and the model's replies,
//! played by the `fake` adapter. Everything else is real. Tool calls go
//! through the policy file, run in the process sandbox, and an `ask` is put
//! to whoever is at the terminal.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use tether_core::tools;
use tether_core::{
    Answerer, AskOutcome, AskRequest, Clock, Run, RunConfig, RunDeps, RunError, SandboxRef,
    SystemClock,
};
use tether_mcp::sandbox_server::{SandboxServer, SERVER};
use tether_mcp::McpClient;
use tether_models::fake::FakeAdapter;
use tether_models::{Block, Completion, CompletionRequest, Message, Role, ToolDef};
use tether_policy::{KillSwitch, RulePolicy};
use tether_sandbox::process::ProcessSandbox;
use tether_sandbox::{Sandbox, SandboxSpec};
use tether_types::RunId;
use tokio::sync::{mpsc, Mutex};

/// A scripted agent: what it is asked, and what the model says each turn.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Script {
    pub(crate) task: String,
    /// One entry per model turn, each a list of content blocks.
    pub(crate) replies: Vec<Vec<Block>>,
    /// What each reply costs, in dollars. Nothing, unless the script says.
    #[serde(default)]
    pub(crate) usd_per_call: f64,
}

impl Script {
    pub(crate) fn read(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading script {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("parsing script {}", path.display()))
    }
}

/// A policy file as a policy.
pub(crate) fn read_policy(path: &Path) -> anyhow::Result<RulePolicy> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading policy {}", path.display()))?;
    RulePolicy::from_toml(&text).with_context(|| format!("loading policy {}", path.display()))
}

/// Puts each `ask` to the terminal and reads `y` or `n` from stdin.
///
/// Stdin is read on its own thread, started at the first ask, so a run that
/// never asks never touches it. Closed stdin means nobody can answer.
#[derive(Default)]
pub struct TerminalAnswerer {
    lines: Mutex<Option<mpsc::UnboundedReceiver<String>>>,
}

fn stdin_lines() -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

#[async_trait]
impl Answerer for TerminalAnswerer {
    async fn answer(&self, ask: &AskRequest) -> AskOutcome {
        let mut lines = self.lines.lock().await;
        let lines = lines.get_or_insert_with(stdin_lines);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(ask.timeout_secs);
        let rule = ask
            .rule
            .as_deref()
            .unwrap_or("none matched, default is ask");
        loop {
            eprint!(
                "\n{}\n  rule: {}\n  allow? [y/n] (unanswered after {} s) ",
                crate::printable(&ask.prompt),
                crate::printable(rule),
                ask.timeout_secs
            );
            let _ = io::stderr().flush();
            let line = match tokio::time::timeout_at(deadline, lines.recv()).await {
                Ok(Some(line)) => line,
                // Stdin is closed, or time is up. End the prompt's line.
                unanswered => {
                    eprintln!();
                    let waited_secs = if unanswered.is_err() {
                        ask.timeout_secs
                    } else {
                        0
                    };
                    return AskOutcome::Unanswered { waited_secs };
                }
            };
            let allow = match line.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => true,
                "n" | "no" => false,
                _ => continue,
            };
            return AskOutcome::Answered {
                allow,
                answered_by: "cli".into(),
                detail: Default::default(),
            };
        }
    }
}

/// A kill switch tripped by Ctrl-C. The first one halts the run at its next
/// event boundary, so the trace ends with the reason; a second one, for a run
/// stuck inside a long call, exits at once.
fn kill_on_sigint() -> KillSwitch {
    let kill = KillSwitch::new();
    trip_on_sigint(&kill);
    kill
}

/// Make Ctrl-C trip `kill`, and a second Ctrl-C exit at once.
pub(crate) fn trip_on_sigint(kill: &KillSwitch) {
    let handle = kill.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            handle.trip("SIGINT");
            eprintln!("\nhalting at the next event boundary; Ctrl-C again to exit now");
        }
        if tokio::signal::ctrl_c().await.is_ok() {
            // Exiting here unwinds nothing, and a sandbox command is in its
            // own process group where the terminal's Ctrl-C does not reach
            // it. Left alone it would carry on with nobody watching.
            tether_sandbox::process::kill_running();
            std::process::exit(130);
        }
    });
}

/// The agent loop: ask the model, run the tools it asks for, feed the
/// results back, stop when it asks for none.
async fn agent(run: &mut Run, task: &str) -> Result<String, RunError> {
    let tools: Vec<ToolDef> = run
        .tools()
        .iter()
        .map(|t| ToolDef {
            name: t.name.clone(),
            description: t.description.clone(),
            input_schema: t.input_schema.clone(),
        })
        .collect();
    let mut messages = vec![Message::text(Role::User, task)];
    loop {
        let request = CompletionRequest {
            model: "fake-1".into(),
            messages: messages.clone(),
            tools: tools.clone(),
            params: json!({}),
        };
        let reply = run.complete(request).await?.message;
        messages.push(reply.clone());

        let mut results = Vec::new();
        let mut said = String::new();
        for block in reply.content {
            match block {
                Block::Text { text } => said.push_str(&text),
                Block::ToolUse {
                    id,
                    name,
                    arguments,
                } => {
                    let result = run.call_tool(&id, &name, arguments).await?;
                    results.push(Block::ToolResult {
                        id,
                        content: json!(result.content),
                        is_error: result.is_error,
                    });
                }
                Block::ToolResult { .. } | Block::Provider { .. } => {}
            }
        }
        if results.is_empty() {
            return Ok(said);
        }
        messages.push(Message {
            role: Role::Tool,
            content: results,
        });
    }
}

pub async fn run(script: &Path, policy: Option<&Path>, dir: &Path) -> anyhow::Result<()> {
    let script = Script::read(script)?;
    // No policy file means no rules, and with no rules every call asks.
    let policy = match policy {
        Some(path) => read_policy(path)?,
        None => RulePolicy::default(),
    };
    // The trace goes here. For this user alone, if it is not there yet,
    // and not made at all for a run that cannot start.
    tetherd::create_private_dir(dir).with_context(|| format!("creating {}", dir.display()))?;

    let sandbox = Arc::new(ProcessSandbox::new());
    let spec = SandboxSpec {
        time_limit_secs: Some(60),
        ..SandboxSpec::new(dir.join("workspace"))
    };
    let handle = sandbox.start(&spec).await?;

    let clock = Arc::new(SystemClock);
    let run_id = format!("run_{}", clock.now_ms());
    let trace = dir.join(format!("{run_id}.jsonl"));
    let config = RunConfig::new(RunId(run_id), trace.clone());
    let builtin: Arc<dyn McpClient> = Arc::new(SandboxServer::new(sandbox.clone(), handle.clone()));
    let servers = tools::server_configs(&policy.config().mcp_servers);
    let tools = tools::connect(Some((SERVER.to_owned(), builtin)), &servers)
        .await
        .context("connecting MCP servers")?;
    let deps = RunDeps {
        model: Arc::new(
            FakeAdapter::new(script.replies.into_iter().map(Completion::new))
                .priced(script.usd_per_call),
        ),
        tools: Arc::new(tools),
        policy: Arc::new(policy),
        sandbox: Some(SandboxRef { sandbox, handle }),
        answerer: Arc::new(TerminalAnswerer::default()),
        kill: kill_on_sigint(),
        clock,
        replay: None,
    };

    let mut run = Run::start(config, deps).await?;
    let outcome = agent(&mut run, &script.task).await;
    // The trace is the record of a halted run too, so always say where it is.
    println!("trace: {}", trace.display());
    let answer = outcome?;
    run.finish(json!(answer)).await?;
    println!("finished: {answer}");
    Ok(())
}

/// `tether tools`: connect what the policy names and print the merged list.
pub async fn tools(policy: Option<&Path>, as_json: bool) -> anyhow::Result<()> {
    let policy = match policy {
        Some(path) => read_policy(path)?,
        None => RulePolicy::default(),
    };
    // The built-in tools need a sandbox to exist, so start a throwaway one.
    let dir = std::env::temp_dir().join(format!("tether-tools-{}", std::process::id()));
    let sandbox: Arc<dyn Sandbox> = Arc::new(ProcessSandbox::new());
    let handle = sandbox.start(&SandboxSpec::new(dir.clone())).await?;
    let builtin: Arc<dyn McpClient> = Arc::new(SandboxServer::new(sandbox.clone(), handle.clone()));
    let servers = tools::server_configs(&policy.config().mcp_servers);
    let outcome = tools::connect(Some((SERVER.to_owned(), builtin)), &servers).await;
    sandbox.stop(handle).await.ok();
    std::fs::remove_dir_all(&dir).ok();
    let registry = outcome.context("connecting MCP servers")?;

    let list = registry.list_tools().await?;
    let servers = registry.servers();
    registry.shutdown().await;

    if as_json {
        let out = json!({
            "servers": servers,
            "tools": list.iter().map(|t| json!({
                "name": t.name,
                "server": t.server,
                "description": t.description,
                "input_schema": t.input_schema,
                "external": t.external,
            })).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    for server in &servers {
        let version = server.protocol_version.as_deref().unwrap_or("-");
        let name = match (&server.server_name, &server.server_version) {
            (Some(n), Some(v)) => format!("{n} {v}"),
            (Some(n), None) => n.clone(),
            _ => String::new(),
        };
        // Names and descriptions are the server's own words: print them
        // with any control characters shown, not obeyed.
        println!(
            "{:<12} {:<8} {:<12} {}",
            server.id,
            server.transport,
            crate::printable(version),
            crate::printable(&name)
        );
        for tool in list.iter().filter(|t| t.server == server.id) {
            let first_line = tool.description.lines().next().unwrap_or("");
            println!(
                "    {:<28} {}",
                crate::printable(&tool.name),
                // One line of a table: the start of the description, not
                // the paragraph some servers write. `--json` has it whole.
                crate::printable(&crate::clip(first_line))
            );
        }
    }
    Ok(())
}

/// How long to wait for a daemon just started to answer on its socket.
const DAEMON_START: Duration = Duration::from_secs(10);

/// How `tether run --endpoint` sets a command up: a run made for it, and
/// Tether given to it as its model provider.
pub struct Endpoint {
    /// The provider its requests go on to: `anthropic` or `openai_compat`.
    pub provider: String,
    /// Replies that stand in for the provider, for a demo or a test.
    pub script: Option<PathBuf>,
    /// The command reports the tools it runs. Without this the run is
    /// model-only.
    pub tool_hook: bool,
}

fn resolve_dir_path(dir: &Path) -> io::Result<PathBuf> {
    let absolute = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()?.join(dir)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            std::path::Component::RootDir => normalized.push(component.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if normalized.exists() {
                    normalized = normalized.canonicalize()?;
                }
                normalized.pop();
            }
            std::path::Component::Normal(part) => normalized.push(part),
        }
    }
    let mut existing = normalized.as_path();
    let mut missing = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        missing.push(name);
        match existing.parent() {
            Some(parent) => existing = parent,
            None => break,
        }
    }
    let mut resolved = if existing.exists() {
        existing.canonicalize()?
    } else {
        existing.to_path_buf()
    };
    for part in missing.into_iter().rev() {
        resolved.push(part);
    }
    Ok(resolved)
}

fn check_socket_path(socket: &Path) -> anyhow::Result<()> {
    let length = socket.as_os_str().len();
    if length > tetherd::MAX_SOCKET_PATH {
        anyhow::bail!(
            "the socket path is {length} bytes and the system allows {}: {}\n\
             Use --dir to choose a shorter path for the run directory.",
            tetherd::MAX_SOCKET_PATH,
            socket.display()
        );
    }
    Ok(())
}

/// Have a daemon serving `<dir>/tetherd.sock`, starting one if nothing
/// answers there. Returns the directory, made and resolved, and the socket.
pub(crate) async fn daemon_up(dir: &Path) -> anyhow::Result<(PathBuf, PathBuf)> {
    let resolved_dir = resolve_dir_path(dir)?;
    check_socket_path(&resolved_dir.join("tetherd.sock"))?;
    // For this user alone, if it is not there yet: it holds the socket and
    // the traces.
    tetherd::create_private_dir(&resolved_dir)
        .with_context(|| format!("creating {}", resolved_dir.display()))?;
    let dir = resolved_dir.canonicalize()?;
    let socket = dir.join("tetherd.sock");
    check_socket_path(&socket)?;

    if tetherd::connect(&socket).await.is_err() {
        // Appended to, as the SDKs do: the log of the daemon before this one
        // is what says why that one went away.
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("tetherd.log"))?;
        let idle = std::env::var("TETHER_IDLE_SECS")
            .unwrap_or_else(|_| tetherd::DEFAULT_IDLE.as_secs().to_string());
        let mut daemon = std::process::Command::new(std::env::current_exe()?);
        daemon
            .arg("daemon")
            .arg("--socket")
            .arg(&socket)
            .args(["--idle-secs", &idle])
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        // Its own process group, so Ctrl-C meant for the agent does not
        // take the daemon, and the runs it holds, down with it.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            daemon.process_group(0);
        }
        daemon.spawn().context("starting the daemon")?;
        let started = std::time::Instant::now();
        while tetherd::connect(&socket).await.is_err() {
            if started.elapsed() > DAEMON_START {
                anyhow::bail!(
                    "the daemon did not come up on {}; see {}",
                    socket.display(),
                    dir.join("tetherd.log").display()
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    Ok((dir, socket))
}

/// Run `command` as the agent, with the daemon up for it to talk to.
/// Returns the command's exit status.
///
/// The daemon is this same binary, started in the background if nothing
/// answers on `<dir>/tetherd.sock`. It outlives this command and exits by
/// itself once it has been idle. Its output goes to `<dir>/tetherd.log`.
///
/// With `endpoint`, a run is created here and the command is given the
/// daemon's HTTP endpoint as its provider's base URL and the run's token as
/// its API key. The run is finished when the command exits, with the
/// command's exit code as its outcome.
pub async fn run_command(
    command: &[String],
    policy: Option<&Path>,
    dir: &Path,
    endpoint: Option<Endpoint>,
) -> anyhow::Result<i32> {
    let Some((program, args)) = command.split_first() else {
        anyhow::bail!("give a script with --script, or the agent's command after --");
    };
    let (dir, socket) = daemon_up(dir).await?;

    let policy = match policy {
        Some(policy) => Some(
            policy
                .canonicalize()
                .with_context(|| format!("policy {}", policy.display()))?,
        ),
        None => None,
    };
    let mut agent = tokio::process::Command::new(program);
    agent
        .args(args)
        .env("TETHER_SOCKET", &socket)
        .env("TETHER_DIR", &dir);
    if let Some(policy) = &policy {
        agent.env("TETHER_POLICY", policy);
    }

    let Some(endpoint) = endpoint else {
        let status = agent.status().await;
        let status = status.with_context(|| format!("running {program}"))?;
        return Ok(status.code().unwrap_or(1));
    };

    // The run is made here, since the command will not make one.
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let script = match &endpoint.script {
        Some(script) => Some(
            script
                .canonicalize()
                .with_context(|| format!("script {}", script.display()))?,
        ),
        None => None,
    };
    let provider = match &script {
        Some(_) => "fake",
        None => endpoint.provider.as_str(),
    };
    let mut daemon = tetherd::connect(&socket).await?;
    let request = tetherd::proto::CreateRunRequest {
        policy_path: policy.as_deref().map(text).unwrap_or_default(),
        provider: provider.to_owned(),
        script_path: script.as_deref().map(text).unwrap_or_default(),
        dir: text(&dir),
        model_only: !endpoint.tool_hook,
        ..Default::default()
    };
    let created = daemon.create_run(request).await;
    let run = created
        .map_err(|status| anyhow::anyhow!("creating the run: {}", status.message()))?
        .into_inner();
    if run.endpoint.is_empty() {
        anyhow::bail!(
            "the daemon on {} serves no HTTP endpoint; it is an older one. \
             Stop it, or use another --dir",
            socket.display()
        );
    }
    eprintln!("tether: recording to {}", run.trace_path);

    // The command gets Tether where its provider's SDK looks for the
    // provider, and the run's token where it looks for the key. The real
    // key is in this process's environment and the daemon's; the command is
    // not given it.
    agent
        .env("TETHER_ENDPOINT", &run.endpoint)
        .env("TETHER_RUN_TOKEN", &run.token)
        .env("TETHER_RUN", &run.run_id)
        .env("TETHER_TRACE", &run.trace_path);
    if matches!(provider, "anthropic" | "fake") {
        agent
            .env("ANTHROPIC_BASE_URL", &run.endpoint)
            .env("ANTHROPIC_API_KEY", &run.token)
            .env_remove("ANTHROPIC_AUTH_TOKEN");
    }
    if matches!(provider, "openai_compat" | "fake") {
        agent
            .env("OPENAI_BASE_URL", format!("{}/v1", run.endpoint))
            .env("OPENAI_API_KEY", &run.token);
    }

    let status = agent.status().await;
    let code = status
        .as_ref()
        .map_or(1, |status| status.code().unwrap_or(1));
    // The command is done, however it went, and so is the run. A run that
    // halted on the way is left halted: its trace already says why.
    // The run's token, which this command holds as its creator. The answer
    // token it was given with it is not passed on to the command: an agent
    // is not the one to answer a question about its own call.
    let finish = tetherd::proto::FinishRequest {
        run_id: run.run_id.clone(),
        outcome_json: serde_json::json!({"exit_code": code}).to_string(),
    };
    let finish = tetherd::for_run(finish, &run.token);
    if let Err(e) = daemon.finish(finish).await {
        eprintln!(
            "tether: the run had stopped before the command did ({}); see {}",
            e.message(),
            run.trace_path
        );
    }
    status.with_context(|| format!("running {program}"))?;
    Ok(code)
}
