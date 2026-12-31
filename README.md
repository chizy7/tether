<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/tether-logo-white.png">
    <source media="(prefers-color-scheme: light)" srcset="assets/tether-logo-black.png">
    <img alt="Tether" src="assets/tether-logo-black.png" width="130">
  </picture>
</p>

<p align="center">
  <strong>Run agents you don't trust on infrastructure you do.</strong>
</p>

<p align="center">
  <a href="https://github.com/chizy7/tether/actions/workflows/ci.yml"><img src="https://github.com/chizy7/tether/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI status"></a>
  <a href="https://github.com/chizy7/tether/releases/latest"><img src="https://img.shields.io/github/v/release/chizy7/tether" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/chizy7/tether" alt="License: Apache-2.0"></a>
</p>

<p align="center">
  <a href="https://chizy7.github.io/tether/getting-started.html">Getting started</a> ·
  <a href="https://chizy7.github.io/tether/wrapping-your-agent.html">Wrapping your agent</a> ·
  <a href="https://chizy7.github.io/tether/policy-reference.html">Policy reference</a> ·
  <a href="https://chizy7.github.io/tether/cli.html">Commands</a>
</p>

Tether records an agent run, replays it, and shows where two runs differ.

- **Record.** Every model call, tool call and policy decision an agent makes
  is written to one trace, whatever the decision was.
- **Replay.** The run is played again from that trace, with no API key, no
  network and no cost, and comes out the same event for event. Change one
  thing, the policy or the prompt, and replay shows what that one thing
  changes.
- **Diff.** Two runs are lined up step by step, down to the message that
  differs and the rule that decided.

![An unmodified Claude Agent SDK agent runs under Tether and its rm is denied by a rule; tether policy test shows which decision a looser policy would change; tether replay plays the run back with no divergence](docs/media/agent-sdk.gif)

The agent does not have to be written for Tether. This is an agent built on
the Claude Agent SDK, started with one command and no change to its model
calls:

```
$ tether run --endpoint --tool-hook --policy tether.toml -- python agent.py
tether: recording to /home/you/agent/.tether/run_1795962899446_0.jsonl
I'll write the note first.
I wrote notes.txt. I was not allowed to run rm, so the directory is as it was.

$ tether replay .tether/run_1795962899446_0.jsonl
replayed .tether/run_1795962899446_0.jsonl to .tether/run_1795962899446_0.replay.jsonl
every request was answered from the recording

$ tether policy test .tether/run_1795962899446_0.jsonl --policy looser.toml
.tether/run_1795962899446_0.jsonl under looser.toml

step  seq  tool         recorded  rule      new    rule
   1    6  agent.Write  allow     write     allow  anything
   2   15  agent.Bash   deny      no-shell  allow  anything  changed
           {"command":"rm -rf ./*","description":"Clear out the directory"}

1 of 2 decisions changed
```

The first command recorded the run and held it to a policy, which refused
the `rm`. The second played it back with nothing live. The third asked what
another policy would have decided about the same calls, and named the rule
on each side. `tether diff a b --decisions` answers the same question for
two runs that happened, and `tether ui <run> --at 15` opens the trace on
that call, with the rule's text beside it:

![The trace viewer open on the denied Bash call of that run, with the decision, the reason and the text of the rule that refused it](docs/media/agent-sdk-ui.jpg)

This is the [Claude Agent SDK example](examples/claude-agent-sdk), and
[How replay works](docs/REPLAY.md) is the long version.

Replay is also what the rest is built on. An eval is a replay of many runs:

![tether eval replays twenty recorded tasks, then asks them again under a changed prompt and reports which fail and why](docs/media/evals.gif)

Twenty tasks were recorded once against a real model. `tether eval` checks the
recordings against assertions at no cost, then asks the same tasks again under
a changed prompt. One now fails: the agent tried `rm`, policy refused it, and
the table names the rule. This is the [evals example](examples/evals).

## Two ways to put an agent under Tether

Tether does not care how your agent is written. It needs the two places where
the agent touches the world: where it asks the model, and where it runs a
tool. There are two ways to give it those.

### Point the agent at Tether

For an agent you cannot or would rather not change: a framework with its own
loop, such as the Claude Agent SDK, or a program such as Pi.

```sh
tether run --endpoint --tool-hook --policy tether.toml -- python agent.py
```

The program is started with Tether as its model provider's base URL and a
per-run token as its API key. Every model call is recorded on its way to the
real provider, and the real key stays with Tether. `--tool-hook` is for an
agent that can call out before and after a tool: it asks Tether before each
one, and its tools are then held to the policy and recorded. Without a hook
the trace holds the model calls alone, and says so.

The glue is small: [under forty lines](examples/claude-agent-sdk) for the
Claude Agent SDK and for [Pi](examples/pi). The agent's tools still run in
the agent's own process. Tether decides and records; the agent's hook
carries a refusal out.

### Give Tether the two call sites

For a loop you own. Here Tether runs the tools itself, in its sandbox, so a
refusal is enforced and not just reported.

```python
import tether

with tether.Run(policy="tether.toml") as run:
    messages = [tether.user("Fix the failing test.")]
    while True:
        reply = run.complete(model="claude-opus-5-5", messages=messages)  # the model call
        messages.append(reply.message)
        results = [run.call_tool(call) for call in reply.tool_calls]      # the tool calls
        if not results:
            break
        messages.append(tether.tool_results(results))
    run.finish(reply.text)
```

The same loop is in the repo as a runnable example in
[Python](examples/raw-loop-py), [TypeScript](examples/raw-loop-ts) and
[Rust](examples/raw-loop), and wrapped around a framework in the
[OpenAI Agents SDK example](examples/openai-agents-sdk).

### The rules

Either way, the rules are in `tether.toml`:

```toml
[budget]
max_usd = 5.00
max_tool_calls = 400

[[rule]]
name = "write-src"
match = { tool = "sandbox.write_file", path = "src/**" }
action = "allow"

[[rule]]
name = "no-rm"
match = { tool = "sandbox.exec", argv0 = "rm" }
action = "deny"
reason = "deleting files is off limits in this run"
```

A rule allows, denies, or asks a person. Anything no rule matches asks. A
budget that runs out halts the run, and a halted run can be resumed, under a
raised budget if that is what stopped it.

## Install

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/chizy7/tether/releases/latest/download/tether-cli-installer.sh | sh
pip install tether-agents     # Python
npm install tether-agents     # or TypeScript
```

The first line installs the `tether` binary for macOS or Linux, on arm64 or
x86-64, into `~/.cargo/bin`. The others install an SDK, which starts the
daemon built into that binary when it needs one. There is no Windows build.

### Try it without an API key

The examples come with a scripted model, so they run with no key and no cost.
The tools are real and run in the sandbox.

```sh
git clone https://github.com/chizy7/tether
cd tether/examples/refuses
tether run --script script.json --policy tether.toml
tether inspect .tether/run_*.jsonl
tether verify .tether/run_*.jsonl
```

The agent in that script tries `rm -rf .`. In the trace you will see the
call, the decision with the rule that made it, and the error the agent got
back:

```
tool.call        exec {"argv":["rm","-rf","."]}
policy.decision  deny: deleting files is off limits in this run (seq 15, rule no-rm)
tool.result      error, 0 ms, "denied by policy: deleting files is off limits in this run"
```

To see the Python loop above run the same way:

```sh
cd ../raw-loop-py
python agent.py
```

## Honest note on sandboxing

The default `process` backend runs commands as plain child processes, as the
user running Tether. **It is not a security boundary** and we will never
describe it as one. It limits the damage of an ordinary mistake:

- Every command starts in the workspace with only `PATH` in its environment,
  and the file tools refuse a path that leaves the workspace.
- A command past its time limit is killed, along with anything it started.
- CPU time and open files are capped (Linux and macOS).
- On Linux only: a memory cap, a filter that refuses a list of system calls,
  no privilege gain through setuid programs, and no internet sockets when the
  run has no network.

What it does not stop: a command can read and write any file you can, by
absolute path or through a symlink. On macOS there is also no memory cap and
no network block, and the missing network block is not reported.

If the agent can run commands you would not run yourself, use the `docker`
backend. It mounts only the workspace, drops every capability and can cut the
network off, but shares the host's kernel, and it is behind the `docker`
cargo feature, so it needs a build from source. `firecracker`, with a
separate kernel, is planned for v1.0. [SECURITY.md](SECURITY.md) has the full
account.

## What it is, and is not

Tether is a **harness**. It runs agents; it does not build them. Bring your
own loop, your own framework and your own prompts. Tether owns what makes a
run safe to leave unattended:

- **Policy**: allow, deny and ask rules in TOML; budgets for tokens, dollars,
  wall clock and tool calls; a kill switch.
- **Tools**: the built-in `exec`, `read_file`, `write_file` and `list_dir`
  run in the sandbox, and any MCP server named in the policy is connected over
  stdio or HTTP and merged into the same list. One policy, one trace path,
  whichever server a tool belongs to; a rule can allow or deny a whole server.
- **Trace**: one append-only JSONL file per run, with a BLAKE3 hash chain.
  Every model call, tool call and decision is in it, whatever the decision
  was.
- **Models**: Anthropic, or any server with an OpenAI-style chat completions
  endpoint.

And what a trace then lets you do:

| Command | What it does |
| --- | --- |
| `tether inspect` | Print a trace in readable form |
| `tether verify` | Check a trace's hash chain and that every stored payload is present |
| `tether replay` | Run a trace again from the recording: no network, no cost. Under a changed policy, it shows what that policy would have decided |
| `tether rerun` | Start the agent's own program again and answer it from a recording until it asks something new. `tether fork --rerun` and `tether eval --rerun` are built on it |
| `tether diff` | Show where two runs diverge. With `--decisions`, every policy decision that differs, with the rule on each side |
| `tether policy test` | Put a policy file to every tool call in a recording, without running anything, and show which decisions it changes |
| `tether eval` | Replay a suite of recorded tasks under a new prompt or model and check each against assertions |
| `tether ui` | Look at a trace in the browser: refusals, asks and halts marked, every decision with the rule behind it. `--export` writes it as one file to share |
| `tether resume` | Carry a halted or crashed run on from its last checkpoint, under another policy if given one |
| `tether pack` | Put a trace and its blobs in one file to share |
| `tether export otlp` | Send a trace to an OpenTelemetry collector as spans |
| `tether tools` | List the tools an agent would see under a policy, by server, without a run |

A framework that makes its model calls itself is wrapped from outside. The
Claude Agent SDK is one: its loop runs inside its own bundled program, with
hooks on tool calls but none on model calls. Tether stands in as its model
endpoint, so its trace has the model requests a replay needs, and its tool
hooks ask Tether before each tool. What Tether cannot do there is run the
tools itself: they stay in the agent's process, outside the sandbox, and a
denial is carried out by the agent's hook.

Not in scope, ever: prompt templates, RAG, memory, agent-builder UIs.

## Status

Pre-alpha. The latest release is 0.9.0.

The trace format is frozen at v0: a trace written today will be readable by
later versions. The command line and the SDKs may still change between minor
versions. [CHANGELOG.md](CHANGELOG.md) lists what changed in each release and
[docs/PLAN.md](docs/PLAN.md) the phases it was built in. What comes next is
on the [roadmap](https://github.com/users/chizy7/projects/8).

## More

`tether ui` on the failed run from the GIF at the top, at the step where
policy refused the `rm`:

![The trace viewer open on the failed run, at the step where policy refused the rm](docs/media/evals-ui.jpg)

The [MCP example](examples/mcp-filesystem): a real model with the sandbox's
tools and an external MCP server's in one list. It writes with the sandbox,
reads through the server, and is refused when it tries to write through the
server. The replay then answers from the recording and starts no server.

![tether tools lists the sandbox tools and an MCP filesystem server's; a real model's write through the server is denied by a rule; the replay does not diverge](docs/media/mcp.gif)

The [steers example](examples/steers): a note posted to a running agent,
which reads it at its next step; its budget raised before the step that
would have halted it; then the same run forked from step 3 under half the
budget, and `tether diff` of the two. Typed at a terminal, with a scripted
model. [Steering a run](docs/steering.md) has the rest.

![Above, a scripted agent works through six steps. Below, tether steer posts a note the agent reads, tether budget amend raises max_usd before the run would have halted, tether inspect shows both in the trace, and tether fork starts the run again from step 3 under half the budget](docs/media/steers.gif)

The same example with one line of its agent changed. `tether rerun` starts
the program again and answers it from the recording, at no cost, until the
fourth step, where the changed line asks something the recording has no
answer to. `tether fork --rerun` makes a fork out of the program itself, so
the note left at the fork point is read. And `tether eval --rerun` does it
for a suite of twenty recordings, with where each task parts from its own.

![One line of an agent is changed. tether rerun plays three steps from the recording and stops at the fourth with the message that differs, tether fork with rerun starts the agent again and it reads a note at step 3, tether inspect shows both traces name the recording as a rerun, and tether eval with rerun shows which of twenty tasks still ask what they asked](docs/media/reruns.gif)

The [refuses example](examples/refuses): an agent tries `rm -rf .`, the
`no-rm` rule denies it, and `tether inspect` shows the call, the decision and
the failed result the agent got back.

![An agent under Tether tries rm -rf, the policy denies it, and tether inspect shows the decision and the rule that made it](docs/media/refuses.gif)

The [replays example](examples/replays): twenty small tasks recorded against
a real model, replayed with no model call and no cost, then run again live
under a changed system prompt, with one table of what changed.

![Twenty tasks recorded against Claude Opus 5.5, replayed at no cost, then run again under a changed prompt, with one table of what changed](docs/media/replays.gif)

The [raw-loop example](examples/raw-loop): a wrapped agent with a scripted
model and real sandboxed tools, then `tether inspect` and `tether verify` on
the trace it left. Recorded at v0.1; traces now carry more events.

![A wrapped agent runs under Tether, then tether inspect prints its trace and tether verify checks it](docs/media/demo.gif)

## Building from source

```sh
cargo test --workspace
```

Rust stable, 1.89 or newer. Tests need no API key.

```
crates/     nine Rust crates; docs/ARCHITECTURE.md has the crate graph
proto/      the gRPC service the SDKs talk to
sdks/       Python and TypeScript clients
examples/   runnable examples, each with its own README
ui/         the trace viewer page, built into the binary
docs/       PLAN, ARCHITECTURE, TRACE_FORMAT, REPLAY, RELEASING
```

## Contributing

[CONTRIBUTING.md](CONTRIBUTING.md) says what belongs in Tether and how to get
a change merged. Report a vulnerability privately, as
[SECURITY.md](SECURITY.md) describes.

## The name

Tether, the agent harness, has nothing to do with Tether the stablecoin
(USDT). The packages are named `tether-agents` so that a search finds this
one.

## License

Apache-2.0.
