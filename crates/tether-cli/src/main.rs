use std::io::{self, Write};
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use tether_trace::{verify, TraceReader};
use tether_types::{Decision, Event, EventType, Payload};

mod agents;
mod budget;
mod diff;
mod eval;
mod export;
mod fork;
mod pack;
mod policy_test;
mod replay;
mod rerun;
mod resume;
mod run;
mod steer;
mod ui;

#[derive(Parser)]
#[command(
    name = "tether",
    version,
    about = "Run agents you don't trust on infrastructure you do."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum ExportCmd {
    /// Export a trace as OpenTelemetry spans: one trace per run, a span per
    /// step, and under it a span for each model call, tool call and policy
    /// decision. Sent as OTLP over HTTP in JSON to a collector, by default
    /// the one at `http://localhost:4318`. The standard variables
    /// `OTEL_EXPORTER_OTLP_ENDPOINT`, `OTEL_EXPORTER_OTLP_HEADERS` and
    /// `OTEL_SERVICE_NAME` are read. No message or tool content is sent.
    Otlp {
        /// Path of the `<run>.jsonl`, or a packed `<run>.tar`.
        run: PathBuf,
        /// Keep reading the trace as it is written and export each span as
        /// it completes, until the run finishes or halts, or Ctrl-C.
        #[arg(long)]
        follow: bool,
        /// The collector's address; `/v1/traces` is added to it.
        #[arg(long, conflicts_with = "out")]
        endpoint: Option<String>,
        /// Write the OTLP requests to this file, one JSON document per
        /// line, and send nothing.
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum PolicyCmd {
    /// Try a policy against a recorded run without running anything: one
    /// row per tool call, with the decision that was recorded and its rule
    /// beside the decision this policy makes and its rule. Exits 0 if no
    /// decision changes, 1 if any does and 2 if the trace or the policy
    /// cannot be read.
    Test {
        /// Path of a `<run>.jsonl` or a packed `<run>.tar`.
        run: String,
        /// The policy to try. Without one, the policy recorded in the trace.
        #[arg(long)]
        policy: Option<PathBuf>,
        /// Print one JSON report in place of the table, for CI.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum BudgetCmd {
    /// Change one limit of a run that is going: raise it before the run
    /// halts on it, or lower it. The amend goes through the run's policy as
    /// the call `tether.budget.amend`, is recorded in the trace whether it
    /// is allowed or refused, and takes hold at the run's next event. Exits
    /// 0 if it was allowed, 1 if policy refused it and 2 if it could not be
    /// asked for. A run that has halted is given other limits with
    /// `tether resume --policy`.
    #[command(group(clap::ArgGroup::new("limit").required(true).multiple(false)))]
    Amend {
        /// The run's id: the name of its trace, without `.jsonl`.
        run: String,
        /// The most tokens the run may use, in and out together.
        #[arg(long, group = "limit", value_name = "TOKENS")]
        max_tokens: Option<u64>,
        /// The most the run may spend, in dollars.
        #[arg(long, group = "limit", value_name = "USD")]
        max_usd: Option<f64>,
        /// The longest the run may take, in seconds.
        #[arg(long, group = "limit", value_name = "SECS")]
        max_wall_secs: Option<u64>,
        /// The most tool calls the run may make.
        #[arg(long, group = "limit", value_name = "CALLS")]
        max_tool_calls: Option<u64>,
        /// Why, for whoever reads the trace.
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
        /// Where the run's daemon is: the `--dir` the run was started with.
        #[arg(long, default_value = ".tether")]
        dir: PathBuf,
    },
}

#[derive(Subcommand)]
enum Cmd {
    /// Run an agent under a policy.
    ///
    /// With `--script`, the agent is a script: a task and the model's
    /// replies, played by tether itself, asking at the terminal when policy
    /// says `ask`. With a command after `--`, the agent is that program: the
    /// daemon is started if it is not running and the program is told where
    /// to find it, in TETHER_SOCKET, TETHER_DIR and TETHER_POLICY.
    ///
    /// With `--endpoint` the program need not know Tether at all: a run is
    /// created for it, and it is given Tether as its model provider, in
    /// ANTHROPIC_BASE_URL and ANTHROPIC_API_KEY (or the OPENAI_ pair). Every
    /// model call it makes is then recorded on its way to the real provider,
    /// whose key stays with Tether.
    Run {
        /// JSON script: `{"task": "...", "replies": [[<content block>, ...], ...]}`,
        /// one list of blocks per model turn. With `--endpoint` and a
        /// command, the replies stand in for the provider and there is no
        /// task. `"usd_per_call": 0.01` beside them prices each reply, so a
        /// dollar budget can be tried without a provider.
        #[arg(long)]
        script: Option<PathBuf>,
        /// Policy file. Without one there are no rules, so every call asks.
        #[arg(long)]
        policy: Option<PathBuf>,
        /// Where the trace and the sandbox workspace go.
        #[arg(long, default_value = ".tether")]
        dir: PathBuf,
        /// Create a run for the command and point it at Tether as its model
        /// provider, by the environment variables its provider's SDK reads.
        #[arg(long, requires = "command")]
        endpoint: bool,
        /// With `--endpoint`: the provider the command's requests go on to,
        /// `anthropic` or `openai_compat`. Its key is read from this
        /// command's environment and is not passed to the command.
        #[arg(long, requires = "endpoint", default_value = "anthropic")]
        provider: String,
        /// With `--endpoint`: the command reports the tools it runs, asking
        /// at POST /v1/tool_calls before each and reporting at POST
        /// /v1/tool_results after, so policy decides on them and the trace
        /// holds them. Without this the run is model-only.
        #[arg(long, requires = "endpoint")]
        tool_hook: bool,
        /// The agent program and its arguments.
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Serve the daemon on a socket. Started by `tether run -- <command>`.
    #[command(hide = true)]
    Daemon {
        #[arg(long)]
        socket: PathBuf,
        /// Exit after this many seconds with no run in progress and no
        /// event stream open. 0 never exits: the daemon stays until it is
        /// stopped.
        #[arg(long, default_value_t = tetherd::DEFAULT_IDLE.as_secs())]
        idle_secs: u64,
        /// The loopback port of the HTTP endpoint. 0 takes any free port.
        #[arg(long, default_value_t = 0)]
        http_port: u16,
    },
    /// Re-run a recorded trace, answering it from the recording: no network
    /// and no cost. Policy is evaluated again, so `--policy` shows what a
    /// changed policy would have decided. Writes a new trace to compare with
    /// `tether diff`. Exits 1 if the replay left the recording and stopped.
    Replay {
        /// Path of the `<run>.jsonl` to replay.
        run: PathBuf,
        /// Where to write the new trace. Default: `<run>.replay.jsonl`.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Hold the replay to this policy instead of the recorded one.
        #[arg(long)]
        policy: Option<PathBuf>,
        /// Replace the system prompt of every replayed request.
        #[arg(long)]
        system: Option<String>,
        /// Ask this model instead of the recorded one, through the same
        /// provider. The recording has no answer from it, so this needs
        /// `--live-after-divergence`.
        #[arg(long, requires = "live_after_divergence")]
        model: Option<String>,
        /// When the replay asks for something the recording does not have,
        /// carry on live: the real model, and real tools in a fresh
        /// workspace beside the new trace.
        #[arg(long)]
        live_after_divergence: bool,
        /// A script to stand in for the live model, as in `tether run`.
        #[arg(long, requires = "live_after_divergence")]
        script: Option<PathBuf>,
        /// When carrying on live, start the MCP servers named by the policy
        /// recorded in the trace. Without this only the servers in a
        /// `--policy` file are started, because a trace can come from
        /// anyone and a stdio server is a command to run.
        #[arg(long, requires = "live_after_divergence")]
        trust_recorded_servers: bool,
    },
    /// Align two traces by step and report where they diverge. Takes the
    /// paths of two `<run>.jsonl`. Exits 0 if they agree, 1 if they diverge
    /// and 2 if either cannot be read.
    ///
    /// With `--decisions`, lists every policy decision that differs between
    /// the two, with the rule on each side, in place of the first
    /// divergence. The exit status is the same.
    Diff {
        a: String,
        b: String,
        /// List every decision that differs, not only the first divergence.
        #[arg(long)]
        decisions: bool,
    },
    /// Replay every recorded task in a suite and check each against the
    /// assertions in the suite's `eval.toml`. With `--system` or `--model`
    /// each task is asked again under the change, live from the first
    /// request that differs, so this makes real, billed model calls. Exits 0
    /// if every task passes, 1 if any fails and 2 if the suite cannot be run.
    Eval {
        /// A directory of recorded traces (`.jsonl` or packed `.tar`) and
        /// an `eval.toml`.
        suite: PathBuf,
        /// Print one JSON report when the suite finishes.
        #[arg(long)]
        json: bool,
        /// Replace the system prompt of every request.
        #[arg(long)]
        system: Option<String>,
        /// Ask this model instead of the recorded one, through the same
        /// provider.
        #[arg(long)]
        model: Option<String>,
        /// Hold every task to this policy instead of its recorded one.
        #[arg(long)]
        policy: Option<PathBuf>,
        /// Where the new traces go. Default: `<suite>/.eval`, replaced on
        /// each run.
        #[arg(long)]
        out: Option<PathBuf>,
        /// A directory of scripts, `<task>.json` each, to stand in for the
        /// live model, as in `tether run --script`. For tests and demos.
        #[arg(long)]
        scripts: Option<PathBuf>,
        /// For tasks asked again live, start the MCP servers named by each
        /// recording's own policy. Without this only the servers in a
        /// `--policy` file are started.
        #[arg(long)]
        trust_recorded_servers: bool,
        /// Run the agent's program again on each task, answered from the
        /// task's recording as `tether rerun` answers it, and check the
        /// new trace. Give the program after `--`. It is told which task it
        /// is on in `TETHER_EVAL_TASK`, the name of the task's trace file,
        /// and what it prints goes to `<task>.log` beside the new trace.
        /// For recordings whose tools Tether ran: a task that is not is
        /// failed with the reason and its program is not started.
        #[arg(long, conflicts_with_all = ["system", "model"])]
        rerun: bool,
        /// With `--rerun`: carry a task that leaves its recording on
        /// against the live model and tools, so its assertions are checked
        /// on a whole run. Without this such a task is stopped there and
        /// reported as `diverged`, neither passed nor failed.
        #[arg(long, requires = "rerun")]
        live_after_divergence: bool,
        /// With `--rerun`: the agent's program and its arguments.
        #[arg(last = true, value_name = "COMMAND")]
        command: Vec<String>,
    },
    /// Look at a trace in the browser: steps down the side, the events of
    /// each, and any stored message or result on a click. Policy refusals,
    /// asks and halts stand out. With two traces, also where they diverge.
    /// Serves on this machine only, until Ctrl-C.
    Ui {
        /// Path of a `<run>.jsonl` or a packed `<run>.tar`.
        run: String,
        /// A second trace, to compare the first with.
        run_b: Option<String>,
        /// The port to serve on. Default: one that is free.
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Do not open a browser; just print the address.
        #[arg(long)]
        no_open: bool,
        /// Open on this event of the first trace, by its `seq`: the number
        /// `inspect`, `diff` and `policy test` print.
        #[arg(long)]
        at: Option<u64>,
        /// Write the page and the trace as one static HTML file and exit,
        /// in place of serving it. The file opens with no server and no
        /// network, so a run can be attached to an issue or posted.
        #[arg(long)]
        export: bool,
        /// With `--export`: where to write. Default: `<run>.html` beside
        /// the first trace. An existing file is not replaced.
        #[arg(long, requires = "export")]
        out: Option<PathBuf>,
        /// With `--export`: the most stored content, in bytes, to put in
        /// the file. Smaller pieces go in first; a piece left out is named
        /// in the file by where it is beside the trace.
        #[arg(long, requires = "export", default_value_t = ui::DEFAULT_INLINE_CAP)]
        inline_cap: u64,
        /// With `--export`: leave every model message out of the file,
        /// prompts and replies both. Tool calls and their results stay.
        #[arg(long, requires = "export")]
        redact_messages: bool,
    },
    /// Send a trace somewhere else in another format.
    Export {
        #[command(subcommand)]
        format: ExportCmd,
    },
    /// List the tools an agent would see under a policy, by server, without
    /// starting a run. Connects every `[[mcp_server]]` the policy names, so
    /// a server that cannot be reached shows up here first.
    Tools {
        /// Policy file. Without one, only the built-in sandbox tools.
        #[arg(long)]
        policy: Option<PathBuf>,
        /// Print the full tool list as JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Work with a policy file.
    Policy {
        #[command(subcommand)]
        cmd: PolicyCmd,
    },
    /// Change the budget of a run that is going.
    Budget {
        #[command(subcommand)]
        cmd: BudgetCmd,
    },
    /// Post a note to the agent of a run that is going.
    ///
    /// A note is a channel and never an injection: Tether puts it in no
    /// model request. The agent gets it when its loop asks for its notes
    /// (`run.steer()` in the SDKs) and decides what to do with it. So the
    /// run has to be one whose agent said it reads notes when it created
    /// the run; a program that only uses the model endpoint
    /// (`tether run --endpoint`) and a run carried on by `tether resume`
    /// cannot be steered, and the note is refused with nothing recorded.
    /// For a run that can be steered, the note goes through the run's
    /// policy as the call `tether.steer` and is in the trace whether it is
    /// allowed or refused.
    /// Exits 0 if it was posted, 1 if policy refused it and 2 if it could
    /// not be posted at all.
    Steer {
        /// The run's id: the name of its trace, without `.jsonl`.
        run: String,
        /// What to tell the agent. At most 4096 bytes.
        text: String,
        /// Where the run's daemon is: the `--dir` the run was started with.
        #[arg(long, default_value = ".tether")]
        dir: PathBuf,
    },
    /// List the agents a policy file can launch: its `[[agent]]` tables.
    ///
    /// Each line has the agent's name and the command line a launch of it
    /// runs, which is the file's and never anything a launch sends.
    /// Exits 0, or 1 if the file has no `[[agent]]` table.
    Agents {
        /// The policy file to read.
        #[arg(long, default_value = "tether.toml")]
        config: PathBuf,
    },
    /// Start the program an `[[agent]]` table names, as a new run.
    ///
    /// It does what `tether run --endpoint --policy <policy> -- <command>
    /// <args>` does, with the table's command line and nothing added to it.
    /// The task is given to the program in its environment, as
    /// `TETHER_TASK`, and is not recorded: the run's `run.created` has its
    /// SHA-256. The launch goes through the run's policy first, as the call
    /// `tether.launch` with the agent's name; a refusal is in the trace and
    /// starts nothing. This returns once the program is started. The daemon
    /// keeps the run, and what the program prints goes to `<run>.log` beside
    /// the trace.
    /// Exits 0 if it was launched, 1 if policy refused it and 2 if it could
    /// not be launched at all.
    Launch {
        /// The `name` of the `[[agent]]` table.
        name: String,
        /// What the program is to do. It finds this in `TETHER_TASK`.
        #[arg(long, default_value = "")]
        task: String,
        /// The policy file that has the table.
        #[arg(long, default_value = "tether.toml")]
        config: PathBuf,
        /// Where traces go and where the daemon is.
        #[arg(long, default_value = ".tether")]
        dir: PathBuf,
    },
    /// Print a trace in readable form. Takes the path of a `<run>.jsonl`.
    Inspect { run: String },
    /// Continue a halted or crashed run from its last checkpoint, appending
    /// to the same trace. The step that was under way is done again, against
    /// the live model and with real tools in a fresh workspace.
    Resume {
        /// Path of the `<run>.jsonl` to resume.
        run: PathBuf,
        /// Hold the run to this policy from here on, in place of the one
        /// in the trace: a raised budget after a budget halt, or changed
        /// rules. The trace records the change. The MCP servers it names
        /// must be the ones the run already has. All four budget limits
        /// are then this policy's, and a `tether budget amend` made before
        /// no longer applies. Without `--policy` the amends in the trace
        /// still hold.
        #[arg(long)]
        policy: Option<PathBuf>,
        /// A script to stand in for the live model, as in `tether run`. Its
        /// replies are the ones still to come.
        #[arg(long)]
        script: Option<PathBuf>,
        /// Start the MCP servers the run's recorded policy names. Needed to
        /// resume a run that used any, and only right for a trace you made:
        /// a stdio server is a command to run.
        #[arg(long)]
        trust_recorded_servers: bool,
    },
    /// Start a new run from the end of a step of another, to try the rest
    /// of it another way: under another policy, or just again.
    ///
    /// The fork gets a new run id and a trace of its own beside the
    /// parent's, which is left as it is. It keeps the parent's steps 1 to
    /// `--at` by reference and holds no copy of them: its `run.created`
    /// names the parent, the last event it keeps and the parent's hash
    /// there, and `tether verify` on the fork checks the parent against
    /// that. `tether pack` puts what it refers to in the tar. From the next
    /// step on it runs live, as `tether resume` does: the real model, real
    /// tools in a fresh workspace `<fork>.workspace` rebuilt by running
    /// again the calls the parent made before, and a plain tool loop in
    /// place of the agent's program, which is not run again. Calls the
    /// parent made to an external server are not made again.
    ///
    /// The fork starts with what the parent had used of its budgets by the
    /// end of the step, so a `--policy` with a limit below that halts it
    /// before its first call. `tether diff <run> <fork>` shows where the
    /// two part. A run whose agent ran its own tools cannot be forked.
    /// Exits 0 if the fork finished, 1 if it halted and 2 if it could not
    /// be made.
    ///
    /// With `--rerun -- <command>` the fork is the agent's own program,
    /// run again: it is started as `tether rerun` starts it and answered
    /// from the recording to the end of the step, at no cost, and from the
    /// step after it is the program that asks, live. That fork's trace is
    /// complete on its own, so `tether replay` reads it, which it does not
    /// a plain fork's; it is forked where its trace has a `run.state` of
    /// `running` with the reason `forked`. A `--note` is there for the
    /// program's next reading of its notes, and a `--policy` holds from
    /// there on, the recording's own up to there. A program that asks
    /// something else before the end of the step did not get to the fork
    /// point: the run halts as diverged and this exits 2, and is never
    /// carried on live early. Otherwise the exit status is the program's.
    ///
    /// With `--rerun` and no command, for a run made by `tether launch`:
    /// the daemon starts the program again from the `[[agent]]` table the
    /// run was launched from, in `--config`, as a launch does, and this
    /// waits for the fork to end. Give the task again with `--task`; the
    /// fork records its own launch, which goes through its policy first.
    /// What the program prints is in `<fork>.log`. A run that was not
    /// launched has no table: give its command.
    Fork {
        /// Path of the `<run>.jsonl` to fork.
        run: PathBuf,
        /// The last step the fork keeps. It goes live at the step after.
        #[arg(long)]
        at: u64,
        /// Hold the fork to this policy in place of its parent's. The MCP
        /// servers it names must be the ones the parent had. All four
        /// budget limits are then this policy's; without `--policy` the
        /// parent's limits hold, with any `tether budget amend` made up to
        /// the step.
        #[arg(long)]
        policy: Option<PathBuf>,
        /// Why the fork was made, recorded on it as a `steer.note`. It
        /// goes through the fork's policy as any note does. Nothing reads
        /// it to the model: a fork is carried on by a plain loop, and a
        /// note is put in no model request.
        #[arg(long)]
        note: Option<String>,
        /// A script to stand in for the live model, as in `tether run`. Its
        /// replies are the ones still to come.
        #[arg(long)]
        script: Option<PathBuf>,
        /// Start the MCP servers the parent's recorded policy names. Needed
        /// to fork a run that used any, and only right for a trace you
        /// made: a stdio server is a command to run.
        #[arg(long)]
        trust_recorded_servers: bool,
        /// Run the agent's program again as the fork: give its command
        /// after `--`, or none for a run that was launched, whose command
        /// is in its `[[agent]]` table. For a run whose tools Tether ran.
        #[arg(long)]
        rerun: bool,
        /// With `--rerun` and no command: the task the parent was launched
        /// with, given to the program again as `TETHER_TASK`. The trace
        /// has its SHA-256 and not its text, so it is checked against
        /// that, and one that differs is refused.
        #[arg(long, default_value = "")]
        task: String,
        /// With `--rerun` and no command: the policy file that has the
        /// `[[agent]]` table the parent was launched from.
        #[arg(long, default_value = "tether.toml")]
        config: PathBuf,
        /// With `--rerun`: the agent's program and its arguments.
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Run an agent's program again, answered from a recording of it.
    ///
    /// The command after `--` is started as `tether run -- <command>`
    /// starts it, and its first run is one the daemon answers from the
    /// recording: every model request and tool call it makes gets the
    /// recorded answer for as long as it asks what the recorded run asked.
    /// No provider is called and no tool runs, so that part costs nothing
    /// and needs no key. Where `tether replay` plays a trace back whatever
    /// the agent's code does today, this runs the code.
    ///
    /// When the program has been given everything in the recording and
    /// asks for more, the run goes on live: the real model, and real tools
    /// in a fresh workspace brought to where the recording left its own.
    /// When it asks something the recording has no answer to before that,
    /// it has diverged: the request is recorded, the run halts with the
    /// reason `diverged`, and this says which request and which message
    /// differs. `--live-after-divergence` carries on live from there
    /// instead.
    ///
    /// The new trace is complete on its own, and names the recording in
    /// its first event. A rerun is for a run whose tools Tether ran: a
    /// recording of a program that ran its own (`tether run --endpoint`)
    /// is refused, since run again it would run them again for real. So
    /// are a fork and a run that was resumed. Exits with the program's
    /// status, or 2 if it diverged and was stopped.
    Rerun {
        /// Path of the `<run>.jsonl` to answer from, or a packed trace.
        run: String,
        /// Hold the run to this policy in place of the recorded one. The
        /// MCP servers it names must be the ones the recording had.
        #[arg(long)]
        policy: Option<PathBuf>,
        /// After a divergence, carry on against the live model and tools.
        /// Without this the run halts there.
        #[arg(long)]
        live_after_divergence: bool,
        /// Where to write the new trace. Default: `<dir>/<run id>.jsonl`.
        #[arg(long)]
        out: Option<PathBuf>,
        /// A script to stand in for the live model, as in `tether run`,
        /// once the run has left its recording. Its replies are the ones
        /// still to come.
        #[arg(long)]
        script: Option<PathBuf>,
        /// Start the MCP servers the recorded policy names, if the run goes
        /// live and calls one. Only right for a trace you made: a stdio
        /// server is a command to run.
        #[arg(long)]
        trust_recorded_servers: bool,
        /// Where the daemon is, and where the new trace goes.
        #[arg(long, default_value = ".tether")]
        dir: PathBuf,
        /// The agent's program and its arguments, after `--`.
        #[arg(last = true, required = true, value_name = "COMMAND")]
        command: Vec<String>,
    },
    /// Verify the BLAKE3 hash chain and blob completeness. Takes the path of a `<run>.jsonl`.
    ///
    /// For a fork, the parent's trace beside it is checked too, up to the
    /// event the fork names, and it fails if the parent is missing or is
    /// not the one the fork was made from.
    Verify { run: String },
    /// Bundle a trace and the blobs it refers to into one tar, after
    /// verifying it. `inspect`, `verify`, `diff` and `replay` take the tar
    /// in place of a `<run>.jsonl`. The tar of a fork also holds the events
    /// it keeps of its parent, so it stands alone.
    Pack {
        /// Path of the `<run>.jsonl` to pack.
        run: PathBuf,
        /// Where to write the tar. Default: `<run>.tar` beside the trace.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Unpack a packed trace and verify what comes out.
    Unpack {
        /// Path of the `<run>.tar`.
        tar: PathBuf,
        /// Directory to unpack into. Default: beside the tar.
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,rmcp=warn")),
        )
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    let result = match cli.cmd {
        Cmd::Run {
            script: Some(script),
            policy,
            dir,
            endpoint: false,
            command,
            ..
        } => {
            if !command.is_empty() {
                anyhow::bail!(
                    "--script plays the agent itself, so it takes no command. \
                     Add --endpoint to run the command with the script as its model"
                );
            }
            run::run(&script, policy.as_deref(), &dir).await
        }
        Cmd::Run {
            script,
            policy,
            dir,
            endpoint,
            provider,
            tool_hook,
            command,
        } => {
            let endpoint = endpoint.then_some(run::Endpoint {
                provider,
                script,
                tool_hook,
            });
            let status = run::run_command(&command, policy.as_deref(), &dir, endpoint).await?;
            // The agent's exit status is this command's.
            std::process::exit(status)
        }
        Cmd::Daemon {
            socket,
            idle_secs,
            http_port,
        } => {
            let idle = std::time::Duration::from_secs(idle_secs);
            tetherd::serve_on(&socket, idle, http_port).await
        }
        Cmd::Tools { policy, json } => run::tools(policy.as_deref(), json).await,
        Cmd::Inspect { run } => pack::open(&run).and_then(|trace| inspect(trace.path())),
        Cmd::Verify { run } => pack::open(&run).and_then(|trace| verify_trace(trace.path())),
        Cmd::Diff { a, b, decisions } => match diff_either(&a, &b, decisions) {
            Ok(true) => Ok(()),
            Ok(false) => std::process::exit(1),
            Err(e) if is_broken_pipe(&e) => Ok(()),
            Err(e) => {
                eprintln!("Error: {e:#}");
                std::process::exit(2)
            }
        },
        Cmd::Policy {
            cmd: PolicyCmd::Test { run, policy, json },
        } => match policy_test::test(&policy_test::Options { run, policy, json }) {
            Ok(true) => Ok(()),
            Ok(false) => std::process::exit(1),
            Err(e) if is_broken_pipe(&e) => Ok(()),
            Err(e) => {
                eprintln!("Error: {e:#}");
                std::process::exit(2)
            }
        },
        Cmd::Replay {
            run,
            out,
            policy,
            system,
            model,
            live_after_divergence,
            script,
            trust_recorded_servers,
        } => {
            let options = replay::Options {
                run,
                out,
                policy,
                system,
                model,
                live: live_after_divergence,
                script,
                attended: true,
                trust_recorded_servers,
            };
            match replay::replay(options).await {
                // The replay left the recording and had nothing to carry on with.
                Ok(false) => std::process::exit(1),
                Ok(true) => Ok(()),
                Err(e) => Err(e),
            }
        }
        Cmd::Export {
            format:
                ExportCmd::Otlp {
                    run,
                    follow,
                    endpoint,
                    out,
                },
        } => {
            let options = export::Options {
                run,
                follow,
                endpoint,
                out,
            };
            export::otlp(options).await
        }
        Cmd::Ui {
            run,
            run_b,
            port,
            no_open,
            at,
            export,
            out,
            inline_cap,
            redact_messages,
        } => {
            let options = ui::Options {
                runs: std::iter::once(run).chain(run_b).collect(),
                port,
                open: !no_open,
                at,
            };
            if export {
                let export = ui::Export {
                    out,
                    inline_cap,
                    redact_messages,
                };
                ui::export(&options, &export)
            } else {
                ui::ui(options).await
            }
        }
        Cmd::Budget {
            cmd:
                BudgetCmd::Amend {
                    run,
                    max_tokens,
                    max_usd,
                    max_wall_secs,
                    max_tool_calls,
                    note,
                    dir,
                },
        } => {
            // One of the four, which clap has seen to. A count is exact as
            // a double up to 2^53, and the daemon refuses one past that.
            let count = |limit: Option<u64>, field| limit.map(|limit| (field, limit as f64));
            let (field, to) = max_usd
                .map(|usd| ("max_usd", usd))
                .or(count(max_tokens, "max_tokens"))
                .or(count(max_wall_secs, "max_wall_secs"))
                .or(count(max_tool_calls, "max_tool_calls"))
                .expect("clap requires a limit");
            match budget::amend(&dir, &run, field, to, note).await {
                Ok(true) => Ok(()),
                Ok(false) => std::process::exit(1),
                Err(e) => {
                    eprintln!("Error: {e:#}");
                    std::process::exit(2)
                }
            }
        }
        Cmd::Agents { config } => match agents::list(&config) {
            Ok(true) => Ok(()),
            Ok(false) => std::process::exit(1),
            Err(e) => {
                eprintln!("Error: {e:#}");
                std::process::exit(2)
            }
        },
        Cmd::Launch {
            name,
            task,
            config,
            dir,
        } => match agents::launch(&config, &name, task, &dir).await {
            Ok(true) => Ok(()),
            Ok(false) => std::process::exit(1),
            Err(e) => {
                eprintln!("Error: {e:#}");
                std::process::exit(2)
            }
        },
        Cmd::Steer { run, text, dir } => match steer::steer(&dir, &run, text).await {
            Ok(true) => Ok(()),
            Ok(false) => std::process::exit(1),
            Err(e) => {
                eprintln!("Error: {e:#}");
                std::process::exit(2)
            }
        },
        Cmd::Resume {
            run,
            policy,
            script,
            trust_recorded_servers,
        } => {
            let (policy, script) = (policy.as_deref(), script.as_deref());
            resume::resume(&run, policy, script, trust_recorded_servers).await
        }
        Cmd::Rerun {
            run,
            policy,
            live_after_divergence,
            out,
            script,
            trust_recorded_servers,
            dir,
            command,
        } => {
            let options = rerun::Options {
                run,
                policy,
                live: live_after_divergence,
                out,
                script,
                trust_recorded_servers,
                dir,
                command,
                fork: None,
                env: Vec::new(),
                output: None,
            };
            match rerun::rerun(options).await {
                Ok(rerun::Outcome::Ran(status)) => std::process::exit(status),
                Ok(rerun::Outcome::Diverged) => std::process::exit(2),
                Err(e) => {
                    eprintln!("Error: {e:#}");
                    std::process::exit(1)
                }
            }
        }
        Cmd::Fork {
            run,
            at,
            policy,
            note,
            script,
            trust_recorded_servers,
            rerun,
            task,
            config,
            command,
        } => {
            if rerun && command.is_empty() {
                // No command: the daemon starts the one in the table the
                // run was launched from. The table says what its model is.
                if script.is_some() || trust_recorded_servers {
                    eprintln!(
                        "Error: --script and --trust-recorded-servers are for a fork whose \
                         command is given after --"
                    );
                    std::process::exit(2)
                }
                let options = rerun::Launched {
                    run,
                    at,
                    policy,
                    note,
                    task,
                    config,
                };
                match rerun::fork_launched(options).await {
                    Ok(rerun::Outcome::Ran(status)) => std::process::exit(status),
                    Ok(rerun::Outcome::Diverged) => std::process::exit(2),
                    Err(e) => {
                        eprintln!("Error: {e:#}");
                        std::process::exit(2)
                    }
                }
            }
            if !task.is_empty() {
                eprintln!(
                    "Error: --task is for a fork made by starting a launched run's program \
                     again: --rerun, with no command after --"
                );
                std::process::exit(2)
            }
            if rerun {
                // The daemon and the fork's trace are where the parent is,
                // as a plain fork's trace is.
                let dir = match run.parent() {
                    Some(dir) if !dir.as_os_str().is_empty() => dir.to_owned(),
                    _ => PathBuf::from("."),
                };
                let options = rerun::Options {
                    run: run.to_string_lossy().into_owned(),
                    policy,
                    live: false,
                    out: None,
                    script,
                    trust_recorded_servers,
                    dir,
                    command,
                    fork: Some(rerun::Fork { at, note }),
                    env: Vec::new(),
                    output: None,
                };
                match rerun::rerun(options).await {
                    Ok(rerun::Outcome::Ran(status)) => std::process::exit(status),
                    Ok(rerun::Outcome::Diverged) => std::process::exit(2),
                    Err(e) => {
                        eprintln!("Error: {e:#}");
                        std::process::exit(2)
                    }
                }
            }
            if !command.is_empty() {
                eprintln!(
                    "Error: a plain fork is carried on by Tether's own loop and starts no \
                     program. To run the agent's program again as the fork, add --rerun"
                );
                std::process::exit(2)
            }
            let options = fork::Options {
                run: &run,
                at,
                policy: policy.as_deref(),
                note,
                script: script.as_deref(),
                trust_recorded_servers,
            };
            match fork::fork(options).await {
                Ok(true) => Ok(()),
                Ok(false) => std::process::exit(1),
                Err(e) => {
                    eprintln!("Error: {e:#}");
                    std::process::exit(2)
                }
            }
        }
        Cmd::Pack { run, out } => pack::pack(&run, out.as_deref()),
        Cmd::Unpack { tar, dir } => pack::unpack(&tar, dir.as_deref()),
        Cmd::Eval {
            suite,
            json,
            system,
            model,
            policy,
            out,
            scripts,
            trust_recorded_servers,
            rerun,
            live_after_divergence,
            command,
        } => {
            match (rerun, command.is_empty()) {
                (true, true) => {
                    eprintln!(
                        "Error: --rerun runs the agent's program on each task: give its \
                         command after --, as in: tether eval suite --rerun -- python agent.py"
                    );
                    std::process::exit(2)
                }
                (false, false) => {
                    eprintln!(
                        "Error: a command after -- is the agent's program, for --rerun: add \
                         --rerun, or leave the command out to replay the suite"
                    );
                    std::process::exit(2)
                }
                _ => {}
            }
            let options = eval::Options {
                suite,
                json,
                system,
                model,
                policy,
                out,
                scripts,
                trust_recorded_servers,
                rerun: rerun.then_some(eval::Rerun {
                    command,
                    live: live_after_divergence,
                }),
            };
            match eval::eval(options).await {
                Ok(true) => Ok(()),
                Ok(false) => std::process::exit(1),
                Err(e) => {
                    eprintln!("Error: {e:#}");
                    std::process::exit(2)
                }
            }
        }
    };
    match result {
        // The reader went away, as in `tether inspect run.jsonl | head`.
        Err(e) if is_broken_pipe(&e) => Ok(()),
        other => other,
    }
}

/// Diff two traces, each a `.jsonl` or a packed tar.
fn diff_either(a: &str, b: &str, decisions: bool) -> anyhow::Result<bool> {
    let (a, b) = (pack::open(a)?, pack::open(b)?);
    diff::diff_traces(a.path(), b.path(), decisions)
}

fn is_broken_pipe(e: &anyhow::Error) -> bool {
    e.downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
}

fn verify_trace(path: &str) -> anyhow::Result<()> {
    let report = verify(path)?;
    let mut out = io::stdout().lock();
    let kept = match report.inherited {
        0 => String::new(),
        n => format!(" and {n} kept of the runs it was forked from"),
    };
    writeln!(
        out,
        "ok: {} events{kept}, {} blobs ({} bytes), head {}",
        report.events, report.blobs, report.blob_bytes, report.head
    )?;
    Ok(())
}

/// One line per event. Stops with an error at the first event that fails
/// verification, after printing everything before it.
fn inspect(path: &str) -> anyhow::Result<()> {
    let mut out = io::stdout().lock();
    for event in TraceReader::open(path)? {
        let event = event?;
        let (kind, summary) = describe(&event);
        writeln!(
            out,
            "{:>5}  step {:<3}  {:<8}  {:<16} {}",
            event.seq,
            event.step,
            printable(&event.agent),
            printable(kind),
            printable(&summary)
        )?;
    }
    Ok(())
}

pub(crate) fn describe(event: &Event) -> (&str, String) {
    match &event.body {
        EventType::RunCreated(data) => {
            let tools = data["tools"].as_array().map_or(0, Vec::len);
            let mut line = format!("run {}, {tools} tools", event.run.0);
            if let Some(parent) = tether_trace::fork::parent_of(event) {
                line.push_str(&format!(
                    ", forked from {} after step {} (its seq {}, {})",
                    parent.run_id, parent.step, parent.seq, parent.hash
                ));
            }
            if let Some(recording) = tether_trace::fork::rerun_of(event) {
                line.push_str(&format!(
                    ", a rerun answered from {} (parent.mode = \"rerun\"; its {} steps, to seq {}, {})",
                    recording.run_id, recording.step, recording.seq, recording.hash
                ));
            }
            let from =
                serde_json::from_value::<tether_types::LaunchedFrom>(data["launched_from"].clone());
            if let Ok(from) = from {
                line.push_str(&format!(
                    ", launched from agent {} by {}, task sha256 {}",
                    from.agent, from.by, from.task_sha256
                ));
                if let (Some(alg), Some(signature)) = (&from.signature_alg, &from.signature) {
                    line.push_str(&format!(", signed {alg} {signature}"));
                }
            }
            ("run.created", line)
        }
        EventType::RunStateChanged {
            state,
            reason,
            policy,
        } => {
            let mut line = format!("{state:?}: {reason}").to_lowercase();
            if policy.is_some() {
                line.push_str(", under a changed policy");
            }
            ("run.state", line)
        }
        EventType::RunChild { child } => ("run.child", child.0.clone()),
        EventType::RunFinished(data) => ("run.finished", format!("outcome {}", data["outcome"])),
        EventType::ModelRequest(req) => (
            "model.request",
            format!(
                "{}/{}, {} messages, {} tools",
                req.provider,
                req.model,
                req.messages.len(),
                req.tools.len()
            ),
        ),
        EventType::ModelResponse(resp) => {
            let mut line = format!(
                "{} in / {} out tokens, {} ms, {} tool calls",
                resp.usage.input_tokens,
                resp.usage.output_tokens,
                resp.latency_ms,
                resp.tool_calls.len()
            );
            if let Some(reason) = &resp.stop_reason {
                line.push_str(&format!(", {reason}"));
            }
            ("model.response", line)
        }
        EventType::ToolCall(call) => {
            // A call to an external server is shown as rules see it,
            // `<server>.<tool>`, so the server is on the line. So is what
            // the operator asked of the run, which is no tool of the agent's.
            let name = if call.external || call.server == tether_types::TETHER_SERVER {
                tether_policy::rules::qualified_name(call)
            } else {
                call.name.clone()
            };
            (
                "tool.call",
                format!("{name} {}", clip(&call.arguments.to_string())),
            )
        }
        EventType::ToolResult(result) => {
            let status = if result.is_error { "error" } else { "ok" };
            let content = match &result.content {
                Payload::Blob { bytes, .. } => format!("blob, {bytes} bytes"),
                Payload::Inline(value) => clip(&value.to_string()),
            };
            (
                "tool.result",
                format!("{status}, {} ms, {content}", result.duration_ms),
            )
        }
        EventType::PolicyDecision {
            subject,
            decision,
            rule,
            ..
        } => {
            let outcome = match decision {
                Decision::Allow => "allow".to_owned(),
                Decision::Deny { reason } => format!("deny: {reason}"),
                Decision::Ask { prompt } => format!("ask: {prompt}"),
            };
            let rule = match rule {
                Some(name) => format!("rule {name}"),
                None => "no rule".to_owned(),
            };
            (
                "policy.decision",
                format!("{outcome} (seq {subject}, {rule})"),
            )
        }
        EventType::PolicyAsk { subject, prompt } => {
            ("policy.ask", format!("{prompt} (seq {subject})"))
        }
        EventType::PolicyAnswer {
            subject,
            answered_by,
            allow,
            device,
            signature,
            signature_alg,
            note,
        } => {
            let answer = if *allow { "allow" } else { "deny" };
            let mut line = format!("{answer} by {answered_by} (seq {subject})");
            if let Some(note) = note {
                line.push_str(&format!(", note {note:?}"));
            }
            if let Some(device) = device {
                line.push_str(&format!(", device {device}"));
            }
            if let Some(signature) = signature {
                let alg = signature_alg.as_deref().unwrap_or("unknown algorithm");
                line.push_str(&format!(", signed {alg} {signature}"));
            }
            ("policy.answer", line)
        }
        EventType::SandboxExec(data) => ("sandbox.exec", clip(&data.to_string())),
        EventType::SandboxExit(data) => ("sandbox.exit", clip(&data.to_string())),
        EventType::BudgetTick { budget, price } => {
            let mut line = format!(
                "{} tokens, ${}, {} s, {} tool calls",
                of(budget.tokens_used, budget.tokens_limit),
                of(format!("{:.4}", budget.usd_used), budget.usd_limit),
                of(budget.wall_secs_used, budget.wall_secs_limit),
                of(budget.tool_calls_used, budget.tool_calls_limit),
            );
            if let Some(price) = price {
                line.push_str(&format!(
                    " (call ${:.4}, prices {})",
                    price.usd, price.table
                ));
            }
            ("budget.tick", line)
        }
        EventType::BudgetAmend {
            field,
            from,
            to,
            by,
            device,
            signature,
            signature_alg,
            note,
        } => {
            let from = match from {
                Some(from) => from.to_string(),
                None => "no limit".to_owned(),
            };
            let mut line = format!("{field} from {from} to {to} by {by}");
            if let Some(note) = note {
                line.push_str(&format!(", note {note:?}"));
            }
            if let Some(device) = device {
                line.push_str(&format!(", device {device}"));
            }
            if let Some(signature) = signature {
                let alg = signature_alg.as_deref().unwrap_or("unknown algorithm");
                line.push_str(&format!(", signed {alg} {signature}"));
            }
            ("budget.amend", line)
        }
        EventType::SteerNote {
            id,
            text,
            by,
            device,
            signature,
            signature_alg,
        } => {
            let mut line = format!("{id} by {by}: {text:?}");
            if let Some(device) = device {
                line.push_str(&format!(", device {device}"));
            }
            if let Some(signature) = signature {
                let alg = signature_alg.as_deref().unwrap_or("unknown algorithm");
                line.push_str(&format!(", signed {alg} {signature}"));
            }
            ("steer.note", line)
        }
        EventType::SteerRead { ids } => {
            ("steer.read", format!("the agent took {}", ids.join(", ")))
        }
        EventType::Checkpoint { step, snapshot } => (
            "checkpoint",
            format!(
                "step {step}, snapshot {}",
                snapshot.as_deref().unwrap_or("none")
            ),
        ),
        EventType::Nondeterminism(data) => ("nondeterminism", clip(&data.to_string())),
        EventType::Ext { r#type, data } => (r#type.as_str(), clip(&data.to_string())),
    }
}

/// `used`, or `used/limit` when there is a limit.
fn of<U: std::fmt::Display, L: std::fmt::Display>(used: U, limit: Option<L>) -> String {
    match limit {
        Some(limit) => format!("{used}/{limit}"),
        None => used.to_string(),
    }
}

/// Keep a summary on one line.
/// `text` made safe to print to a terminal. What is printed often comes out
/// of a trace or from an MCP server, which is to say from anyone, and a
/// control character there could move the cursor, erase a line or forge
/// one. Each is shown as its escape instead.
pub(crate) fn printable(text: &str) -> String {
    if !text.chars().any(char::is_control) {
        return text.to_owned();
    }
    text.chars()
        .flat_map(|c| {
            if c.is_control() {
                c.escape_default().collect::<Vec<char>>()
            } else {
                vec![c]
            }
        })
        .collect()
}

pub(crate) fn clip(text: &str) -> String {
    const MAX: usize = 80;
    if text.chars().count() <= MAX {
        return text.to_owned();
    }
    let mut clipped: String = text.chars().take(MAX).collect();
    clipped.push_str("...");
    clipped
}
