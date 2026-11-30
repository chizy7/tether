# Concepts

Five words carry the whole project. Everything in the CLI, the SDKs and the
trace format is one of them or built from them.

## Run

One execution of one agent, from `tether run` or `Run(...)` in an SDK to the
agent saying it is done. A run has an id, a trace file, a sandbox and a
policy. It is in one of five states: created, running, suspended (waiting on
a human answer), halted (stopped by budget, kill switch, error or an
unanswered ask; resumable), or finished (the agent's own exit). Every change
of state is an event in the trace with its reason.

## Step

One agent turn: a model request, the policy decision on it, the response,
then zero or more tool calls, each with its own decision and result. Steps
are numbered from 1. `diff` aligns two traces by step, `eval` reports per
task in steps, and a checkpoint is written at the end of each one.

## Trace

The record of a run: one JSONL file, one event per line, append-only, with a
BLAKE3 hash chain so a trace that was truncated or edited in place fails
`verify`. The chain is not a signature: it catches accidents, not someone
who rewrites the whole file. Every
model request and response, every tool call and result, every policy
decision and every budget tick is in it. Large payloads live beside it in a
content-addressed blob store, one blob per message, so a growing
conversation costs one new blob per step.

The trace is the only state Tether keeps. A run is reconstructable from its
trace and nothing else, which is what makes the next two words possible.
The format is frozen and specified in [TRACE_FORMAT.md](TRACE_FORMAT.md).

## Policy

A TOML file that decides what the agent may do. Rules match a tool call by
tool name, command, path or server and say `allow`, `deny` or `ask`; the
first match wins and the default is `ask`. Budgets cap tokens, dollars, wall
clock and tool calls. The same file names the external MCP servers a run
connects to. The policy is recorded whole in every trace, so a trace always
carries the rules it ran under. The full key list is in the
[policy reference](policy-reference.md).

Tether decides; the sandbox enforces. A denied call never reaches a tool,
and the agent sees an ordinary failed result with the reason.

## Replay

Running a trace again with every answer taken from the recording. Model
requests are matched to recorded responses, tool calls to recorded results,
and timings are restored rather than measured, so a replayed trace equals
the original line for line. No model is called, no tool runs, nothing costs
anything.

Replay is also where questions get asked. `replay --policy` re-evaluates a
different policy against the same recording, and `diff` names the decision
that changed. `replay --system` or `--model`, with `--live-after-divergence`,
plays the recording until the first request that differs and goes live from
there; `eval` does that across a suite and scores the results. `resume`
is replay up to the last checkpoint, then live. [REPLAY.md](REPLAY.md) is
the long version.

## The two things Tether is not

It is not a framework. It has no opinion about how your agent loops, what
it is prompted with or how it remembers. The agent emits model requests and
tool requests; Tether answers them.

And the default `process` sandbox is not a security boundary. It starts
commands in the workspace with only `PATH` in the environment, keeps the
file tools inside the workspace, applies resource limits and, on Linux, a system call
filter, and that is all: a command can still reach any file you can, by its
absolute path. The `docker` backend mounts only the workspace and has its
own network namespace; a separate kernel comes with the Firecracker backend
in v1.0.
[SECURITY.md](https://github.com/chizy7/tether/blob/master/SECURITY.md) and
[ARCHITECTURE.md](ARCHITECTURE.md) say exactly what each one isolates.
