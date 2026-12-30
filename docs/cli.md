# Command reference

Generated from the `tether` and `tether-link` binaries by `scripts/cli_docs.py`. Do not edit by hand; the text is each command's own `--help`.

## `tether`

```text
Run agents you don't trust on infrastructure you do.

Usage: tether <COMMAND>

Commands:
  run      Run an agent under a policy
  replay   Re-run a recorded trace, answering it from the recording: no network and no cost. Policy is evaluated again, so `--policy` shows what a changed policy would have decided. Writes a new trace to compare with `tether diff`. Exits 1 if the replay left the recording and stopped
  diff     Align two traces by step and report where they diverge. Takes the paths of two `<run>.jsonl`. Exits 0 if they agree, 1 if they diverge and 2 if either cannot be read
  eval     Replay every recorded task in a suite and check each against the assertions in the suite's `eval.toml`. With `--system` or `--model` each task is asked again under the change, live from the first request that differs, so this makes real, billed model calls. Exits 0 if every task passes, 1 if any fails and 2 if the suite cannot be run
  ui       Look at a trace in the browser: steps down the side, the events of each, and any stored message or result on a click. Policy refusals, asks and halts stand out. With two traces, also where they diverge. Serves on this machine only, until Ctrl-C
  export   Send a trace somewhere else in another format
  tools    List the tools an agent would see under a policy, by server, without starting a run. Connects every `[[mcp_server]]` the policy names, so a server that cannot be reached shows up here first
  policy   Work with a policy file
  budget   Change the budget of a run that is going
  steer    Post a note to the agent of a run that is going
  agents   List the agents a policy file can launch: its `[[agent]]` tables
  launch   Start the program an `[[agent]]` table names, as a new run
  inspect  Print a trace in readable form. Takes the path of a `<run>.jsonl`
  resume   Continue a halted or crashed run from its last checkpoint, appending to the same trace. The step that was under way is done again, against the live model and with real tools in a fresh workspace
  fork     Start a new run from the end of a step of another, to try the rest of it another way: under another policy, or just again
  rerun    Run an agent's program again, answered from a recording of it
  verify   Verify the BLAKE3 hash chain and blob completeness. Takes the path of a `<run>.jsonl`
  pack     Bundle a trace and the blobs it refers to into one tar, after verifying it. `inspect`, `verify`, `diff` and `replay` take the tar in place of a `<run>.jsonl`. The tar of a fork also holds the events it keeps of its parent, so it stands alone
  unpack   Unpack a packed trace and verify what comes out
  help     Print this message or the help of the given subcommand(s)

Options:
  -h, --help     Print help
  -V, --version  Print version
```

## `tether run`

```text
Run an agent under a policy.

With `--script`, the agent is a script: a task and the model's replies, played by tether itself, asking at the terminal when policy says `ask`. With a command after `--`, the agent is that program: the daemon is started if it is not running and the program is told where to find it, in TETHER_SOCKET, TETHER_DIR and TETHER_POLICY.

With `--endpoint` the program need not know Tether at all: a run is created for it, and it is given Tether as its model provider, in ANTHROPIC_BASE_URL and ANTHROPIC_API_KEY (or the OPENAI_ pair). Every model call it makes is then recorded on its way to the real provider, whose key stays with Tether.

Usage: tether run [OPTIONS] [-- <COMMAND>...]

Arguments:
  [COMMAND]...
          The agent program and its arguments

Options:
      --script <SCRIPT>
          JSON script: `{"task": "...", "replies": [[<content block>, ...], ...]}`, one list of blocks per model turn. With `--endpoint` and a command, the replies stand in for the provider and there is no task. `"usd_per_call": 0.01` beside them prices each reply, so a dollar budget can be tried without a provider

      --policy <POLICY>
          Policy file. Without one there are no rules, so every call asks

      --dir <DIR>
          Where the trace and the sandbox workspace go
          
          [default: .tether]

      --endpoint
          Create a run for the command and point it at Tether as its model provider, by the environment variables its provider's SDK reads

      --provider <PROVIDER>
          With `--endpoint`: the provider the command's requests go on to, `anthropic` or `openai_compat`. Its key is read from this command's environment and is not passed to the command
          
          [default: anthropic]

      --tool-hook
          With `--endpoint`: the command reports the tools it runs, asking at POST /v1/tool_calls before each and reporting at POST /v1/tool_results after, so policy decides on them and the trace holds them. Without this the run is model-only

  -h, --help
          Print help (see a summary with '-h')
```

## `tether replay`

```text
Re-run a recorded trace, answering it from the recording: no network and no cost. Policy is evaluated again, so `--policy` shows what a changed policy would have decided. Writes a new trace to compare with `tether diff`. Exits 1 if the replay left the recording and stopped

Usage: tether replay [OPTIONS] <RUN>

Arguments:
  <RUN>  Path of the `<run>.jsonl` to replay

Options:
      --out <OUT>               Where to write the new trace. Default: `<run>.replay.jsonl`
      --policy <POLICY>         Hold the replay to this policy instead of the recorded one
      --system <SYSTEM>         Replace the system prompt of every replayed request
      --model <MODEL>           Ask this model instead of the recorded one, through the same provider. The recording has no answer from it, so this needs `--live-after-divergence`
      --live-after-divergence   When the replay asks for something the recording does not have, carry on live: the real model, and real tools in a fresh workspace beside the new trace
      --script <SCRIPT>         A script to stand in for the live model, as in `tether run`
      --trust-recorded-servers  When carrying on live, start the MCP servers named by the policy recorded in the trace. Without this only the servers in a `--policy` file are started, because a trace can come from anyone and a stdio server is a command to run
  -h, --help                    Print help
```

## `tether diff`

```text
Align two traces by step and report where they diverge. Takes the paths of two `<run>.jsonl`. Exits 0 if they agree, 1 if they diverge and 2 if either cannot be read.

With `--decisions`, lists every policy decision that differs between the two, with the rule on each side, in place of the first divergence. The exit status is the same.

Usage: tether diff [OPTIONS] <A> <B>

Arguments:
  <A>
          

  <B>
          

Options:
      --decisions
          List every decision that differs, not only the first divergence

  -h, --help
          Print help (see a summary with '-h')
```

## `tether eval`

```text
Replay every recorded task in a suite and check each against the assertions in the suite's `eval.toml`. With `--system` or `--model` each task is asked again under the change, live from the first request that differs, so this makes real, billed model calls. Exits 0 if every task passes, 1 if any fails and 2 if the suite cannot be run

Usage: tether eval [OPTIONS] <SUITE> [-- <COMMAND>...]

Arguments:
  <SUITE>       A directory of recorded traces (`.jsonl` or packed `.tar`) and an `eval.toml`
  [COMMAND]...  With `--rerun`: the agent's program and its arguments

Options:
      --json                    Print one JSON report when the suite finishes
      --system <SYSTEM>         Replace the system prompt of every request
      --model <MODEL>           Ask this model instead of the recorded one, through the same provider
      --policy <POLICY>         Hold every task to this policy instead of its recorded one
      --out <OUT>               Where the new traces go. Default: `<suite>/.eval`, replaced on each run
      --scripts <SCRIPTS>       A directory of scripts, `<task>.json` each, to stand in for the live model, as in `tether run --script`. For tests and demos
      --trust-recorded-servers  For tasks asked again live, start the MCP servers named by each recording's own policy. Without this only the servers in a `--policy` file are started
      --rerun                   Run the agent's program again on each task, answered from the task's recording as `tether rerun` answers it, and check the new trace. Give the program after `--`. It is told which task it is on in `TETHER_EVAL_TASK`, the name of the task's trace file, and what it prints goes to `<task>.log` beside the new trace. For recordings whose tools Tether ran: a task that is not is failed with the reason and its program is not started
      --live-after-divergence   With `--rerun`: carry a task that leaves its recording on against the live model and tools, so its assertions are checked on a whole run. Without this such a task is stopped there and reported as `diverged`, neither passed nor failed
  -h, --help                    Print help
```

## `tether ui`

```text
Look at a trace in the browser: steps down the side, the events of each, and any stored message or result on a click. Policy refusals, asks and halts stand out. With two traces, also where they diverge. Serves on this machine only, until Ctrl-C

Usage: tether ui [OPTIONS] <RUN> [RUN_B]

Arguments:
  <RUN>    Path of a `<run>.jsonl` or a packed `<run>.tar`
  [RUN_B]  A second trace, to compare the first with

Options:
      --port <PORT>              The port to serve on. Default: one that is free [default: 0]
      --no-open                  Do not open a browser; just print the address
      --at <AT>                  Open on this event of the first trace, by its `seq`: the number `inspect`, `diff` and `policy test` print
      --export                   Write the page and the trace as one static HTML file and exit, in place of serving it. The file opens with no server and no network, so a run can be attached to an issue or posted
      --out <OUT>                With `--export`: where to write. Default: `<run>.html` beside the first trace. An existing file is not replaced
      --inline-cap <INLINE_CAP>  With `--export`: the most stored content, in bytes, to put in the file. Smaller pieces go in first; a piece left out is named in the file by where it is beside the trace [default: 8388608]
      --redact-messages          With `--export`: leave every model message out of the file, prompts and replies both. Tool calls and their results stay
  -h, --help                     Print help
```

## `tether export`

```text
Send a trace somewhere else in another format

Usage: tether export <COMMAND>

Commands:
  otlp  Export a trace as OpenTelemetry spans: one trace per run, a span per step, and under it a span for each model call, tool call and policy decision. Sent as OTLP over HTTP in JSON to a collector, by default the one at `http://localhost:4318`. The standard variables `OTEL_EXPORTER_OTLP_ENDPOINT`, `OTEL_EXPORTER_OTLP_HEADERS` and `OTEL_SERVICE_NAME` are read. No message or tool content is sent
  help  Print this message or the help of the given subcommand(s)

Options:
  -h, --help  Print help
```

### `tether export otlp`

```text
Export a trace as OpenTelemetry spans: one trace per run, a span per step, and under it a span for each model call, tool call and policy decision. Sent as OTLP over HTTP in JSON to a collector, by default the one at `http://localhost:4318`. The standard variables `OTEL_EXPORTER_OTLP_ENDPOINT`, `OTEL_EXPORTER_OTLP_HEADERS` and `OTEL_SERVICE_NAME` are read. No message or tool content is sent

Usage: tether export otlp [OPTIONS] <RUN>

Arguments:
  <RUN>  Path of the `<run>.jsonl`, or a packed `<run>.tar`

Options:
      --follow               Keep reading the trace as it is written and export each span as it completes, until the run finishes or halts, or Ctrl-C
      --endpoint <ENDPOINT>  The collector's address; `/v1/traces` is added to it
      --out <OUT>            Write the OTLP requests to this file, one JSON document per line, and send nothing
  -h, --help                 Print help
```

## `tether tools`

```text
List the tools an agent would see under a policy, by server, without starting a run. Connects every `[[mcp_server]]` the policy names, so a server that cannot be reached shows up here first

Usage: tether tools [OPTIONS]

Options:
      --policy <POLICY>  Policy file. Without one, only the built-in sandbox tools
      --json             Print the full tool list as JSON instead of a table
  -h, --help             Print help
```

## `tether policy`

```text
Work with a policy file

Usage: tether policy <COMMAND>

Commands:
  test  Try a policy against a recorded run without running anything: one row per tool call, with the decision that was recorded and its rule beside the decision this policy makes and its rule. Exits 0 if no decision changes, 1 if any does and 2 if the trace or the policy cannot be read
  help  Print this message or the help of the given subcommand(s)

Options:
  -h, --help  Print help
```

### `tether policy test`

```text
Try a policy against a recorded run without running anything: one row per tool call, with the decision that was recorded and its rule beside the decision this policy makes and its rule. Exits 0 if no decision changes, 1 if any does and 2 if the trace or the policy cannot be read

Usage: tether policy test [OPTIONS] <RUN>

Arguments:
  <RUN>  Path of a `<run>.jsonl` or a packed `<run>.tar`

Options:
      --policy <POLICY>  The policy to try. Without one, the policy recorded in the trace
      --json             Print one JSON report in place of the table, for CI
  -h, --help             Print help
```

## `tether budget`

```text
Change the budget of a run that is going

Usage: tether budget <COMMAND>

Commands:
  amend  Change one limit of a run that is going: raise it before the run halts on it, or lower it. The amend goes through the run's policy as the call `tether.budget.amend`, is recorded in the trace whether it is allowed or refused, and takes hold at the run's next event. Exits 0 if it was allowed, 1 if policy refused it and 2 if it could not be asked for. A run that has halted is given other limits with `tether resume --policy`
  help   Print this message or the help of the given subcommand(s)

Options:
  -h, --help  Print help
```

### `tether budget amend`

```text
Change one limit of a run that is going: raise it before the run halts on it, or lower it. The amend goes through the run's policy as the call `tether.budget.amend`, is recorded in the trace whether it is allowed or refused, and takes hold at the run's next event. Exits 0 if it was allowed, 1 if policy refused it and 2 if it could not be asked for. A run that has halted is given other limits with `tether resume --policy`

Usage: tether budget amend [OPTIONS] <--max-tokens <TOKENS>|--max-usd <USD>|--max-wall-secs <SECS>|--max-tool-calls <CALLS>> <RUN>

Arguments:
  <RUN>  The run's id: the name of its trace, without `.jsonl`

Options:
      --max-tokens <TOKENS>     The most tokens the run may use, in and out together
      --max-usd <USD>           The most the run may spend, in dollars
      --max-wall-secs <SECS>    The longest the run may take, in seconds
      --max-tool-calls <CALLS>  The most tool calls the run may make
      --note <TEXT>             Why, for whoever reads the trace
      --dir <DIR>               Where the run's daemon is: the `--dir` the run was started with [default: .tether]
  -h, --help                    Print help
```

## `tether steer`

```text
Post a note to the agent of a run that is going.

A note is a channel and never an injection: Tether puts it in no model request. The agent gets it when its loop asks for its notes (`run.steer()` in the SDKs) and decides what to do with it. So the run has to be one whose agent said it reads notes when it created the run; a program that only uses the model endpoint (`tether run --endpoint`) and a run carried on by `tether resume` cannot be steered, and the note is refused with nothing recorded. For a run that can be steered, the note goes through the run's policy as the call `tether.steer` and is in the trace whether it is allowed or refused. Exits 0 if it was posted, 1 if policy refused it and 2 if it could not be posted at all.

Usage: tether steer [OPTIONS] <RUN> <TEXT>

Arguments:
  <RUN>
          The run's id: the name of its trace, without `.jsonl`

  <TEXT>
          What to tell the agent. At most 4096 bytes

Options:
      --dir <DIR>
          Where the run's daemon is: the `--dir` the run was started with
          
          [default: .tether]

  -h, --help
          Print help (see a summary with '-h')
```

## `tether agents`

```text
List the agents a policy file can launch: its `[[agent]]` tables.

Each line has the agent's name and the command line a launch of it runs, which is the file's and never anything a launch sends. Exits 0, or 1 if the file has no `[[agent]]` table.

Usage: tether agents [OPTIONS]

Options:
      --config <CONFIG>
          The policy file to read
          
          [default: tether.toml]

  -h, --help
          Print help (see a summary with '-h')
```

## `tether launch`

```text
Start the program an `[[agent]]` table names, as a new run.

It does what `tether run --endpoint --policy <policy> -- <command> <args>` does, with the table's command line and nothing added to it. The task is given to the program in its environment, as `TETHER_TASK`, and is not recorded: the run's `run.created` has its SHA-256. The launch goes through the run's policy first, as the call `tether.launch` with the agent's name; a refusal is in the trace and starts nothing. This returns once the program is started. The daemon keeps the run, and what the program prints goes to `<run>.log` beside the trace. Exits 0 if it was launched, 1 if policy refused it and 2 if it could not be launched at all.

Usage: tether launch [OPTIONS] <NAME>

Arguments:
  <NAME>
          The `name` of the `[[agent]]` table

Options:
      --task <TASK>
          What the program is to do. It finds this in `TETHER_TASK`
          
          [default: ""]

      --config <CONFIG>
          The policy file that has the table
          
          [default: tether.toml]

      --dir <DIR>
          Where traces go and where the daemon is
          
          [default: .tether]

  -h, --help
          Print help (see a summary with '-h')
```

## `tether inspect`

```text
Print a trace in readable form. Takes the path of a `<run>.jsonl`

Usage: tether inspect <RUN>

Arguments:
  <RUN>  

Options:
  -h, --help  Print help
```

## `tether resume`

```text
Continue a halted or crashed run from its last checkpoint, appending to the same trace. The step that was under way is done again, against the live model and with real tools in a fresh workspace

Usage: tether resume [OPTIONS] <RUN>

Arguments:
  <RUN>  Path of the `<run>.jsonl` to resume

Options:
      --policy <POLICY>         Hold the run to this policy from here on, in place of the one in the trace: a raised budget after a budget halt, or changed rules. The trace records the change. The MCP servers it names must be the ones the run already has. All four budget limits are then this policy's, and a `tether budget amend` made before no longer applies. Without `--policy` the amends in the trace still hold
      --script <SCRIPT>         A script to stand in for the live model, as in `tether run`. Its replies are the ones still to come
      --trust-recorded-servers  Start the MCP servers the run's recorded policy names. Needed to resume a run that used any, and only right for a trace you made: a stdio server is a command to run
  -h, --help                    Print help
```

## `tether fork`

```text
Start a new run from the end of a step of another, to try the rest of it another way: under another policy, or just again.

The fork gets a new run id and a trace of its own beside the parent's, which is left as it is. It keeps the parent's steps 1 to `--at` by reference and holds no copy of them: its `run.created` names the parent, the last event it keeps and the parent's hash there, and `tether verify` on the fork checks the parent against that. `tether pack` puts what it refers to in the tar. From the next step on it runs live, as `tether resume` does: the real model, real tools in a fresh workspace `<fork>.workspace` rebuilt by running again the calls the parent made before, and a plain tool loop in place of the agent's program, which is not run again. Calls the parent made to an external server are not made again.

The fork starts with what the parent had used of its budgets by the end of the step, so a `--policy` with a limit below that halts it before its first call. `tether diff <run> <fork>` shows where the two part. A run whose agent ran its own tools cannot be forked. Exits 0 if the fork finished, 1 if it halted and 2 if it could not be made.

With `--rerun -- <command>` the fork is the agent's own program, run again: it is started as `tether rerun` starts it and answered from the recording to the end of the step, at no cost, and from the step after it is the program that asks, live. That fork's trace is complete on its own, so `tether replay` reads it, which it does not a plain fork's; it is forked where its trace has a `run.state` of `running` with the reason `forked`. A `--note` is there for the program's next reading of its notes, and a `--policy` holds from there on, the recording's own up to there. A program that asks something else before the end of the step did not get to the fork point: the run halts as diverged and this exits 2, and is never carried on live early. Otherwise the exit status is the program's.

With `--rerun` and no command, for a run made by `tether launch`: the daemon starts the program again from the `[[agent]]` table the run was launched from, in `--config`, as a launch does, and this waits for the fork to end. Give the task again with `--task`; the fork records its own launch, which goes through its policy first. What the program prints is in `<fork>.log`. A run that was not launched has no table: give its command.

Usage: tether fork [OPTIONS] --at <AT> <RUN> [-- <COMMAND>...]

Arguments:
  <RUN>
          Path of the `<run>.jsonl` to fork

  [COMMAND]...
          With `--rerun`: the agent's program and its arguments

Options:
      --at <AT>
          The last step the fork keeps. It goes live at the step after

      --policy <POLICY>
          Hold the fork to this policy in place of its parent's. The MCP servers it names must be the ones the parent had. All four budget limits are then this policy's; without `--policy` the parent's limits hold, with any `tether budget amend` made up to the step

      --note <NOTE>
          Why the fork was made, recorded on it as a `steer.note`. It goes through the fork's policy as any note does. Nothing reads it to the model: a fork is carried on by a plain loop, and a note is put in no model request

      --script <SCRIPT>
          A script to stand in for the live model, as in `tether run`. Its replies are the ones still to come

      --trust-recorded-servers
          Start the MCP servers the parent's recorded policy names. Needed to fork a run that used any, and only right for a trace you made: a stdio server is a command to run

      --rerun
          Run the agent's program again as the fork: give its command after `--`, or none for a run that was launched, whose command is in its `[[agent]]` table. For a run whose tools Tether ran

      --task <TASK>
          With `--rerun` and no command: the task the parent was launched with, given to the program again as `TETHER_TASK`. The trace has its SHA-256 and not its text, so it is checked against that, and one that differs is refused
          
          [default: ""]

      --config <CONFIG>
          With `--rerun` and no command: the policy file that has the `[[agent]]` table the parent was launched from
          
          [default: tether.toml]

  -h, --help
          Print help (see a summary with '-h')
```

## `tether rerun`

```text
Run an agent's program again, answered from a recording of it.

The command after `--` is started as `tether run -- <command>` starts it, and its first run is one the daemon answers from the recording: every model request and tool call it makes gets the recorded answer for as long as it asks what the recorded run asked. No provider is called and no tool runs, so that part costs nothing and needs no key. Where `tether replay` plays a trace back whatever the agent's code does today, this runs the code.

When the program has been given everything in the recording and asks for more, the run goes on live: the real model, and real tools in a fresh workspace brought to where the recording left its own. When it asks something the recording has no answer to before that, it has diverged: the request is recorded, the run halts with the reason `diverged`, and this says which request and which message differs. `--live-after-divergence` carries on live from there instead.

The new trace is complete on its own, and names the recording in its first event. A rerun is for a run whose tools Tether ran: a recording of a program that ran its own (`tether run --endpoint`) is refused, since run again it would run them again for real. So are a fork and a run that was resumed. Exits with the program's status, or 2 if it diverged and was stopped.

Usage: tether rerun [OPTIONS] <RUN> -- <COMMAND>...

Arguments:
  <RUN>
          Path of the `<run>.jsonl` to answer from, or a packed trace

  <COMMAND>...
          The agent's program and its arguments, after `--`

Options:
      --policy <POLICY>
          Hold the run to this policy in place of the recorded one. The MCP servers it names must be the ones the recording had

      --live-after-divergence
          After a divergence, carry on against the live model and tools. Without this the run halts there

      --out <OUT>
          Where to write the new trace. Default: `<dir>/<run id>.jsonl`

      --script <SCRIPT>
          A script to stand in for the live model, as in `tether run`, once the run has left its recording. Its replies are the ones still to come

      --trust-recorded-servers
          Start the MCP servers the recorded policy names, if the run goes live and calls one. Only right for a trace you made: a stdio server is a command to run

      --dir <DIR>
          Where the daemon is, and where the new trace goes
          
          [default: .tether]

  -h, --help
          Print help (see a summary with '-h')
```

## `tether verify`

```text
Verify the BLAKE3 hash chain and blob completeness. Takes the path of a `<run>.jsonl`.

For a fork, the parent's trace beside it is checked too, up to the event the fork names, and it fails if the parent is missing or is not the one the fork was made from.

Usage: tether verify <RUN>

Arguments:
  <RUN>
          

Options:
  -h, --help
          Print help (see a summary with '-h')
```

## `tether pack`

```text
Bundle a trace and the blobs it refers to into one tar, after verifying it. `inspect`, `verify`, `diff` and `replay` take the tar in place of a `<run>.jsonl`. The tar of a fork also holds the events it keeps of its parent, so it stands alone

Usage: tether pack [OPTIONS] <RUN>

Arguments:
  <RUN>  Path of the `<run>.jsonl` to pack

Options:
      --out <OUT>  Where to write the tar. Default: `<run>.tar` beside the trace
  -h, --help       Print help
```

## `tether unpack`

```text
Unpack a packed trace and verify what comes out

Usage: tether unpack [OPTIONS] <TAR>

Arguments:
  <TAR>  Path of the `<run>.tar`

Options:
      --dir <DIR>  Directory to unpack into. Default: beside the tar
  -h, --help       Print help
```

`tether-link` is a separate binary, for [watching a run from your phone](remote-phone.md).

## `tether-link`

```text
Watch and answer Tether runs from a paired phone.

The link runs beside the daemon and dials out to a relay, which passes encrypted frames between it and the phone and reads none of them. A phone can watch runs, answer the asks a policy raised, halt a run and resume a halted one. It cannot change a policy, and nothing it sends becomes a command line.

Usage: tether-link [OPTIONS] <COMMAND>

Commands:
  serve    Serve paired phones until stopped. Run it in each project you want to reach, or name the projects
  pair     Pair a phone: shows a QR code to scan, then asks for the six digits the phone shows. Stop `tether-link serve` first if it is running
  devices  List the paired devices, or revoke one
  help     Print this message or the help of the given subcommand(s)

Options:
      --config-dir <DIR>
          Where the link keeps its identity and its paired devices. Default: `$TETHER_LINK_DIR`, else `~/.config/tether-link`

  -h, --help
          Print help (see a summary with '-h')

  -V, --version
          Print version
```

## `tether-link serve`

```text
Serve paired phones until stopped. Run it in each project you want to reach, or name the projects

Usage: tether-link serve [OPTIONS]

Options:
      --config-dir <DIR>  Where the link keeps its identity and its paired devices. Default: `$TETHER_LINK_DIR`, else `~/.config/tether-link`
      --relay <URL>       The relay's address, `ws://` or `wss://`. Default: the relay the link was paired through
      --project <DIR>     A project directory, the one holding `.tether`. Repeat for more. Default: the current directory
  -h, --help              Print help
```

## `tether-link pair`

```text
Pair a phone: shows a QR code to scan, then asks for the six digits the phone shows. Stop `tether-link serve` first if it is running

Usage: tether-link pair [OPTIONS]

Options:
      --config-dir <DIR>  Where the link keeps its identity and its paired devices. Default: `$TETHER_LINK_DIR`, else `~/.config/tether-link`
      --relay <URL>       The relay's address, `ws://` or `wss://`. Needed the first time
  -h, --help              Print help
```

## `tether-link devices`

```text
List the paired devices, or revoke one

Usage: tether-link devices [OPTIONS] [COMMAND]

Commands:
  revoke  Unpair a device. A running `serve` drops it within a second
  help    Print this message or the help of the given subcommand(s)

Options:
      --config-dir <DIR>  Where the link keeps its identity and its paired devices. Default: `$TETHER_LINK_DIR`, else `~/.config/tether-link`
  -h, --help              Print help
```

### `tether-link devices revoke`

```text
Unpair a device. A running `serve` drops it within a second

Usage: tether-link devices revoke [OPTIONS] <DEVICE_ID>

Arguments:
  <DEVICE_ID>  The device's id, as `tether-link devices` lists it

Options:
      --config-dir <DIR>  Where the link keeps its identity and its paired devices. Default: `$TETHER_LINK_DIR`, else `~/.config/tether-link`
  -h, --help              Print help
```
