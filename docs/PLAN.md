# Tether: Project Plan

**One-liner:** Run agents you don't trust on infrastructure you do. A
model-agnostic, MCP-native runtime that sandboxes, budgets, records and replays
any agent.

## Positioning

A framework is the brain wiring: loop structure, tool descriptions, memory.
A harness is everything that makes an agent safe to run unattended: isolation,
limits, an audit trail, replay of a failure and a test of the fix against it.
LangGraph, OpenAI Agents SDK, Pydantic AI, Mastra and the Claude Agent SDK
compete on the first. Almost nobody ships the second well.

The wedge is the trace. Every model call, tool call and policy decision is an
event in one open format. Replay, diff and eval fall out of that one decision.

## Non-goals

Tether wraps your agent; it does not replace it. PR test: does this run
agents, or build them?

- No prompt templates or prompt management
- No RAG, vector stores or retrieval
- No agent-builder UI or visual workflow editor
- No opinion on how the agent loop is structured
- No hosted service in v1; local and self-hosted only

## Phases

Ship on the 4-week cadence even when a phase is thin. A harness nobody can try
is a design doc. Each phase is named by what it proves; the demo is the
acceptance test. Cut features before cutting the demo.

| Phase | Weeks | Ships | Demo |
| --- | --- | --- | --- |
| v0.1 it records | 1 to 4 | Core loop, Anthropic adapter, process sandbox, JSONL traces, `tether run`, `tether inspect`, `tether verify` | Wrap a toy coding agent and show a full trace |
| v0.2 it refuses | 5 to 8 | Policy engine, budgets, `ask` mode with CLI prompt, kill switch, Docker sandbox | Agent tries `rm -rf`, Tether blocks it, trace shows why |
| v0.3 it replays | 9 to 12 | Checkpoint and resume, deterministic replay, `tether diff`, `tether pack`, OpenAI adapter, `tetherd` and Python SDK, one-line install | Fix a prompt, replay 20 recorded tasks, diff outcomes |
| v0.4 it evals | 13 to 16 | `tether eval` over a trace suite, OpenTelemetry export, TypeScript SDK, trace viewer. **Launch.** | Eval suite and viewer on the README |
| v0.5 it connects | after launch | MCP client for external servers over stdio and HTTP, one tool list, rules by server | A real model, the sandbox and an MCP server under one policy |
| v0.6 it replays anything | 4 weeks | Tether as the model endpoint, policy what-if over a recording, decision diff in CLI and viewer, static replay export, Pi and Claude Agent SDK examples | An unmodified agent gets a replayable trace from a `base_url` change; a denied call is explained by the rule that flipped |
| v0.7 it reaches you | 4 weeks | `ListRuns`, `Events.from_seq`, persistent daemon, operator credential, `Resume` RPC, `remote.proto` and `relay.proto`, the `tether-link` crate | A run started on a laptop; a phone paired by QR; an ask answered on the phone; `tether inspect` shows `policy.answer` with the device and its signature |
| v0.8 it steers | after 0.7 | `budget.amend` and `steer.note` events, `Fork`, `Steer`, `AmendBudget` and `Launch` on the daemon and the phone, `remote.proto` 0.3, `[[agent]]` launch specs | From the phone: a note a live agent reads on its next step, a budget raised before the halt, and the run forked from an earlier step under a tighter one, with `tether diff` showing where they part |
| v0.9 it reruns | after 0.8 | `tether rerun`: the agent's own program run again against a recording, answered from it until it asks something new; `fork --rerun` so a fork's live half is the agent and takes notes; `eval --rerun` for agent-code regressions; `Fork.rerun` on the phone | One line of the agent changed; `tether rerun` plays five steps from the recording at no cost and stops at the sixth with the request that differs; `fork --rerun --at 3 --note` and the agent prints the note at step 4 |
| v1.0 it isolates | after 0.9 | Firecracker backend, stability promise (trace, policy file, CLI, SDKs), plugin API deferred to 1.x | Untrusted agent runs in a microVM with the same trace |

The week numbers are the plan's sizes, not dates: the phases shipped faster
than that. Reassess after launch on stars, issues, and whether anyone besides
the maintainer has wrapped an agent with it.

## Shipped

What each release contains is in [CHANGELOG.md](https://github.com/chizy7/tether/blob/master/CHANGELOG.md). The
checklists the phases were built from are in this file's git history.

| Phase | Released | Demo |
| --- | --- | --- |
| v0.1 it records | 2026-11-18, untagged | [raw-loop](https://github.com/chizy7/tether/tree/master/examples/raw-loop) |
| v0.2 it refuses | 2026-11-18, untagged | [refuses](https://github.com/chizy7/tether/tree/master/examples/refuses) |
| v0.3 it replays | 2026-11-21, v0.3.0 | [replays](https://github.com/chizy7/tether/tree/master/examples/replays) |
| v0.4 it evals | 2026-11-22, v0.4.0 | [evals](https://github.com/chizy7/tether/tree/master/examples/evals) |
| v0.5 it connects | 2026-11-22, v0.5.0 | [mcp-filesystem](https://github.com/chizy7/tether/tree/master/examples/mcp-filesystem) |
| v0.6 it replays anything | 2026-11-29, v0.6.0 | [claude-agent-sdk](https://github.com/chizy7/tether/tree/master/examples/claude-agent-sdk) |
| v0.7 it reaches you | 2026-12-12, v0.7.0 | [Watching a run from your phone](remote-phone.md) |
| v0.8 it steers | 2026-12-27, v0.8.0 | [Steering a run](steering.md) |
| v0.9 it reruns | 2026-12-30, v0.9.0 | [steers, "Run it again"](https://github.com/chizy7/tether/tree/master/examples/steers#run-it-again) |

0.4.1 was a correction and not a phase: the docs and package keywords had
said Tether connected to MCP servers before any client existed. v0.5 built
the client.

The v0.7 demo was cut short on 2026-12-12, by the maintainer's decision:
the recording is the app in the iOS simulator against the loopback relay,
paired by the typed code, and it ends on the Approve screen. The answer on a
real phone through the hosted relay, and `tether inspect` showing
`policy.answer` with the device and its signature, are covered by the
link's integration tests and not by the recording. A fuller recording
replaces `docs/media/phone.gif` when the app and the relay can make one.

The v0.8 demo is not the one the phases table describes, and was shipped
that way on 2026-12-27: the recording is typed at a terminal with the
operator credential and is not sent from a phone, because the app had no
screens for steering yet, so it shows `by operator` and no device or
signature. It is the [steers example](https://github.com/chizy7/tether/tree/master/examples/steers),
a paced copy of the `raw-loop-py` loop, and its fork runs under half of the
raised limit. A phone doing the same, with `link:<device>` and the signature
in `tether inspect`, is covered by the link's end-to-end tests against the
stand-in phone. A recording of the app replaces `docs/media/steers.gif`
when the app can make one.

v0.8 left one thing open: a fork was carried on by Tether's plain loop,
took no notes, and its trace could not be replayed. v0.9 built the other
kind, a fork made by running the agent's own program again. A plain fork
is as it was.

The v0.9 demo differs from the phases table in its step numbers, and was
shipped that way on 2026-12-30: the changed agent is stopped at its fourth
step, not its sixth, and the fork is at step 2 with the note read at step
3. The recording is `docs/media/reruns.gif`, made by
`examples/steers/reruns.tape` with scripted models. `Fork.rerun` from a
phone is covered by the link's end-to-end tests against the stand-in phone
and is not in the recording.

Where v0.9 was built differently from its checklist, which is in this
file's git history: a `Fork` with `rerun` from a phone is signed as a kind
of its own, `fork_rerun` ([REMOTE.md](REMOTE.md) decision 31), because the
signed bytes of a plain fork do not cover the new fields; `tether eval
--rerun` runs its tasks one after another, reports a task that left its
recording as `diverged` and not as a failure, and tells the program its
task in `TETHER_EVAL_TASK`; and the SDKs expose no clock or random source,
so [Making an agent rerunnable](wrapping-your-agent.md#making-an-agent-rerunnable)
says to keep both out of a request or get them through a tool.

Still open: rerun of `--endpoint` and `model_only` runs, whose tools would
run again for real, and of a plain fork; a clock and a random source read
from the run in the SDKs; `tether-link` in the release archives; fork of a
`model_only` run (decision 7); steering of `--endpoint` runs (decision 8);
a queue in the relay (decision 13); `ask` for a `tether.*` call, which is
refused (`ask_unsupported`).

## Next: v1.0

v1.0 "it isolates": Firecracker, and the stability promise (trace schema,
`tether.toml`, CLI, SDK surface, `v1` proto package). The plugin API (#41)
moves to 1.x: freeze the rule language first, watch what people cannot
express, then add the escape hatch. The Firecracker design constraints from
#40 (restore reseeding, snapshot compatibility metadata, block-image
workspaces, tap plus host filtering) are part of it. The checklist is not
written yet: write it here, in dependency order and one PR per item, before
any code.

Still to do from the launch, by the maintainer: the `mcp` topic back on the
repository, and the post to the MCP community, which waited for the client.

## Stack decisions

| Layer | Choice | Why |
| --- | --- | --- |
| Core | Rust stable, tokio | Fits the safety story; sandbox code needs low-level control |
| CLI | clap | Standard |
| Serialization | serde, JSONL | Human-readable, `jq`-friendly, append-only |
| Hashing | BLAKE3 | Several GB/s per core; a million events chain in well under a second |
| Trace index | SQLite via rusqlite, if one is ever needed | Zero-ops local cache for `inspect` and `diff`; never the source of truth. Not built: measured in v0.3 and not needed yet |
| SDK boundary | tonic (gRPC) over Unix socket | One protocol for Python and TypeScript; less maintenance than bindings |
| MCP client | `rmcp` behind a trait, cargo feature | Protocol tracking is someone else's job; the trait keeps the exit |
| Sandbox | `process` default, `docker` v0.2, `firecracker` v1.0 | Ship the honest baseline first; claim no more than it isolates |
| Models | Anthropic, and any server with an OpenAI-style chat completions endpoint, which covers local ones such as Ollama | One trait, swap behind a flag |
| Observability | OpenTelemetry export | Plugs into what teams already run |
| Release | cargo-dist, `curl \| sh`, `pip install tether-agents` | One-line install by v0.3 |

## Risks

| Risk | Response |
| --- | --- |
| Scope creep into framework territory | Every PR answers: does this run agents or build them? |
| Sandboxing is the hard part; overclaiming destroys trust | Ship `process` as the labelled baseline; add Docker and Firecracker in order |
| Solo maintainer burnout | Phases are small and each ends in a release; stop at any of them |
| A funded player ships the same thing | Defend with the trace format and the replay story |
| MCP protocol shifts | One trait, `rmcp` behind it, and a list of protocol versions each release will talk to |
| Thin demos | Each phase is its demo; cut features before the demo |
