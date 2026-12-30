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

Left open by v0.8: re-running the agent's own program against the
recording, so that a fork's live half is the agent and can be steered (the
"not built" item in [REPLAY.md](REPLAY.md)). That is v0.9, below. Until then a fork is carried on by Tether's plain
loop, takes no notes, and its trace cannot be replayed. A rule that says
`ask` for a `tether.*` call refuses it (`ask_unsupported`). Also open:
`tether-link` in the release archives; fork of a `model_only` run
(decision 7); steering of `--endpoint` runs (decision 8); a queue in the
relay (decision 13).

## v0.9 checklist: it reruns

Why this phase, and why before v1.0: nothing in Tether runs an agent's
program twice. `tether replay` reads the recorded requests out of the trace
and answers them from the recording; the program is never started. That is
why a fork is carried on by Tether's plain loop, takes no notes, and cannot
be replayed, and why `tether eval` can test a prompt or a policy but not the
agent's code. v0.9 adds the other half: start the program again, answer
every request it makes from the recording for as long as it asks what it
asked before, and go live where the recording ends or where the person
said. A fork made that way is the agent, so it reads notes; an eval made
that way is a regression test for agent code with no API key. It comes
before v1.0 because it changes the daemon and SDK contract (a run that is
answered from a recording), and the stability promise should be made after
that contract exists, not a week before it. The v1.0 content is unchanged
and follows.

What already exists and is reused, so the phase is composition more than
invention: `ReplayModel` in `tether-core` matches a request to the recording
by message hash and hands over to a live adapter after divergence;
`ReplayParts` builds the model, tools and answerer for a replayed run;
`Launch` starts a program with `TETHER_ATTACH` so the program's `Run()`
attaches to a run the daemon made; `fork_point` finds the seq at the end of
a step; the workspace rebuild before the first live tool call. A rerun is
`ReplayParts` with `Live` set, behind a run the program attaches to.

Scope rule for the whole phase: a rerun is for runs whose tools Tether ran.
A `--endpoint` run's program runs its own tools, so a rerun of it would run
them again for real (an email sent twice) while Tether answered its model
calls from the recording; that is refused with the reason, as a fork of a
`model_only` run is (decisions 7 and 8). The matched part of a rerun costs
nothing and is marked in the trace as a replay's is today; the live part is
a normal run.

Demo that closes the phase: `examples/steers` recorded once; one line of its
agent changed so step 4 asks for a different file; `tether rerun run.jsonl
-- python agent.py` plays steps 1 to 3 from the recording at no cost and
stops at step 4 with the message that differs; `tether fork run.jsonl
--rerun --at 2 --note "skip the tests" -- python agent.py` and the agent
prints the note at step 3; `tether eval --rerun` over the twenty recordings
of the `replays` example against a changed agent, with one table of which
tasks still ask the same questions and where the others part.

- [x] **PR 1: `tether rerun`.** Scope: `tether rerun <run>.jsonl [--policy FILE] [--live-after-divergence] [--out PATH] -- <command> [args]` starts a daemon for the command as `tether run` does, makes the run from the recording's `ReplayParts` with `Live` set from the current provider and sandbox, and starts the program with `TETHER_ATTACH` so its first `Run()` is this run; every `Complete`, `CallTool` and `TakeSteers` is answered from the recording while it matches, as `tether replay` answers them, and the recorded prices and usage are reported with no live cost; where the recording ends the run goes live under the recorded policy (or `--policy`); a request that matches nothing before the recording ends is a divergence: the run is halted with reason `diverged`, `tether rerun` prints which request and which message differs as `replay` does today and exits 2, unless `--live-after-divergence`. The new trace is complete on its own (the program's requests are recorded as it makes them, so nothing is carried by reference) and `run.created.data.parent` is set to `{run_id, step, seq, hash, mode: "rerun"}` naming the recording, its last step and its last event; `mode` is a new optional key inside the existing `parent` object, absent on a fork, and `TRACE_FORMAT.md` says so in the same PR. A rerun of a `model_only` run, of a `--endpoint` run with a tool hook, or of a trace whose program made no `CreateRun` of its own (a `--script` run) is refused with the reason before anything starts. Touches `crates/tether-core` (a `rerun` module beside `fork.rs`, `ReplayParts` taking an attached driver), `crates/tetherd` (the attached run served from a recording, divergence as a halt reason), `crates/tether-cli`, `sdks/python` and `sdks/typescript` (nothing new in the API: `Run()` attaches as a launched program's does, and the README says a program that is rerun must ask the same questions in the same order, with what usually breaks that: the date in a prompt, a shuffled list, a directory listing), `docs/TRACE_FORMAT.md`, `crates/tether-types/tests/`; `compat.rs` untouched. Depends on nothing. Done when: a test records `examples/raw-loop-py` under the fake provider, reruns it unchanged, and the new trace has the same model requests and tool calls in the same order, every `model.response` marked as served from the recording, zero live cost, and `tether diff` reports no divergence; a test changes one reply of the fake script so the program's third request differs and `tether rerun` exits 2 naming request 3 and the message that differs, with the trace halted `diverged` at that seq; the same with `--live-after-divergence` finishes live; a test reruns a `model_only` trace and is refused before the program starts; a test reruns a recording that posted a note and the program's `run.steer()` gets the same note at the same request. As built (#142): the daemon makes the run through a new `Rerun` RPC on `tether.proto`, operator only, and `tether rerun` also takes `--script` (replies for the live half, as `replay` and `fork` have), `--trust-recorded-servers` and `--dir`. Three things differ from the scope above. A `--script` recording is not refused, because nothing in a trace says what drove the run: it is rerun like any other, and a program that never attaches is reported and exits 1. No flag was added to `model.response`: a replay's has none today, and a matched response is the recorded event again, with its message hash, usage, `latency_ms`, timestamp and the recorded price on its tick, which is what the tests check along with the live model never being asked. The divergence tests change one line of the program and not a script reply, since a rerun's replies are the recording's and no reply can change what the program asks third. Also built: a recorded launch is left out of a rerun, which has no `launched_from` (the program was started by whoever reran it); a live `Steer` or `AmendBudget` is refused while a rerun is on its recording; a daemon with no provider key still answers the recorded part and halts on the first live request. The TypeScript SDK attaches by the same `Attach` call and was not run end to end here.
- [x] **PR 2: `fork --rerun`.** Scope: `tether fork <run>.jsonl --at <step> --rerun [--note TEXT] [--policy FILE] -- <command>`: as PR 1 to the end of `step`, then live with the program driving, under the fork's policy and the parent's budget counters as a plain fork has them; a `--note` is posted as a `steer.note` on the fork at the fork point, so the program's next `run.steer()` after `step` takes it, which closes the demo the v0.8 phases table described; the trace is complete on its own, so `tether replay` of a rerun fork works, which a plain fork's does not; `parent` carries `mode: "rerun"` as in PR 1 and the fork's `step`. `tether fork` without `--rerun` is unchanged. A divergence before `step` is the PR 1 failure, exit 2: the program did not retrace the recording to the point asked for, and that is reported, never papered over by going live early. Touches `crates/tether-core/src/fork.rs`, `crates/tether-cli`, `docs/steering.md` (the fork section: two kinds of fork now, what each can do), `docs/REPLAY.md` ("Carry on live" and the "not built" paragraph rewritten; a "Re-running the agent" section). Depends on PR 1. Done when: a test forks the `steers` recording at step 2 with `--rerun --note` and the program prints the note at step 3, the trace has `steer.note` then `steer.read` after the fork point, and `tether replay` of the fork trace reports no divergence; a test with `--policy` tightening `max_usd` below the parent's spend at `step` halts on the first live tick; a test that changes the program so step 1 differs exits 2 and the fork trace is halted `diverged` before `step`; `tether diff parent fork` names the first live step as where they part. As built (#143): the fork point is in the fork's own trace as a `run.state` of `running` with the reason `forked`, the marker a plain fork opens with, followed by a `budget.tick` and the note; with `--policy` the marker carries the policy's text, as a resume marker does, and that is how a reader of the trace alone knows which policy held where (no new event type; `TRACE_FORMAT.md` "Reruns"). The recording's own policy holds up to the marker, so the kept steps come out as recorded whatever the fork's policy says. The fork under a limit below the parent's spend halts before its first live request, on the tick written at the fork point, and not on a tick after a live call: nothing live is asked of a run already over its limit, as with a plain fork. The note and its reading are in the kept step by step number, since a step begins at its `model.request`; `tether diff` adds a line saying the fork parts there and which step is the first live one. A note for a recording whose program reads none (not `steerable`) is refused before anything starts. `tether replay` and `tether rerun` of the fork's trace write the marker again and take its policy up in the same place. On the daemon it is `RerunRequest.at_step` and `.note`; the `Fork` RPC is untouched until PR 3. The trace goes beside the parent's, as a plain fork's does, and the daemon is the one in that directory. Two things found by review and fixed in the PR: a policy the caller gives to `tether rerun` holds past a policy on a recorded fork marker even when its text is the one the recording started under; and a kept step that ends in a call its policy refused is forked after that call, never inside the step, with a program that skips the call halted as diverged.
- [x] **PR 3: rerun from the daemon, by launch spec.** Scope: `Fork` RPC gains `rerun: bool`; with it the daemon starts the program from the `[[agent]]` table named by the parent's `launched_from.agent`, with the same `TETHER_TASK` only if the caller supplies the task again (the trace holds its SHA-256, not the text, so the daemon checks the hash and refuses a task that does not match), and otherwise with no task; a parent with no `launched_from`, or whose table is gone from `tether.toml`, answers `FAILED_PRECONDITION` naming which; the operator credential as for `Fork`; `tether fork --rerun` with no `-- command` takes the same path. `RunSummary.rerunnable` on the daemon's own proto (the remote field is PR 4). Touches `proto/tether.proto`, `crates/tetherd`, `crates/tether-cli`, `docs/steering.md` (launches: a launched run can be rerun from the phone; others only from the terminal where the command is). Depends on PR 2. Done when: a test launches a spec, forks it with `rerun = true` and the right task, and the fork is driven by a new process of the spec's command with the note delivered; a test with the wrong task is refused; a test on a run with no `launched_from` is refused with that reason; `tether fork --rerun` with no command on a launched run works and on an SDK-started run says to give the command. As built (#144): the trace names the table and not the file it was in, so `ForkRequest` also takes `config_path`, as `LaunchRequest` does, and the command line takes `--config` (default `tether.toml`) and `--task`. The fork records a launch of its own, since the daemon starting a program is the side effect `tether.launch` is there to govern: its `run.created` has a `launched_from` with who asked this time and the hash of the task given this time, and the launch's three events are made again where the recording has them, decided by the policy the run starts under, before the program is started (`Driver::Attached { launched }`; `tether rerun -- <command>` still leaves the recorded launch out, as in PR 1). So a rerun fork is itself `rerunnable`. No event type or field is added. With no task the program is started with an empty one, as a launch with none, and if the parent had a task the fork halts as diverged at its first request. Once live, the fork is answered by what answered the parent if this daemon holds it, and otherwise by the recorded provider with the daemon's key, or the table's `script` for `fake`. MCP servers of a parent the daemon only found are not started. `RunSummary.rerunnable` is read from the trace alone (launched, and nothing refuses a rerun of it); whether the table is still in the file is found out by the `Fork`. With no command the CLI waits for the fork to end and reports as with one; `--script` and `--trust-recorded-servers` are refused there.
- [x] **PR 4: `remote.proto` 0.5.0.** Scope: `Fork.rerun` and `Fork.task` (the task text, only with `rerun`, checked against the hash as in PR 3; it is inside the Noise session, so the relay never sees it), `RunSummary.rerunnable` (`launched_from` present, its table present, tools run by Tether), one forward-compat entry in the session vectors, no change to the signed bytes (the two fields are inside `Fork` and `SignedBytes("fork", ...)` already covers the message; `REMOTE.md` says so and the vectors prove it). `tether-link` serves it and marks the fork's first live step with the existing `FORKED` marker plus `rerun = true` on the `RunSummary`. `relay.proto` unchanged. Touches `proto/remote.proto` and its block in `docs/REMOTE.md`, `proto/remote-session-vectors.json`, `crates/tether-link`. Depends on PR 3. Done when: `scripts/check_proto_docs.py` and the `swift-protobuf` step pass; the link's end-to-end test forks a launched run from the stand-in phone with `rerun = true` and tails the fork to the step where the note is read; a `Fork` without `rerun` from a 0.4 phone behaves as before. **Tag `remote-proto/v0.2.8` on the merge commit the same day.** As built (#149): the scope above is wrong about the signed bytes. `SignedBytes("fork", ...)` is a list of six fields and does not cover the message, so `rerun` and `task` would have been unsigned. A `Fork` with `rerun` is signed as a kind of its own, `fork_rerun`, with the task in it (`REMOTE.md` decision 31, decided 2026-12-28); `fork` is byte for byte what it was and none of the existing vectors changed. `remote-vectors.json` gains two `fork_rerun` vectors and the session vectors gain `request_fork_rerun`, which a link from before 0.5 reads as a plain fork whose signature does not hold, so it refuses and never makes a plain fork of a rerun. `RunSummary` gains two fields, `rerunnable` and `rerun`. With `rerun` the note may be empty, since the device is recorded in the fork's `launched_from` and the note is for the agent. The link sends a rerun only to a daemon that says the run is `rerunnable`, which a daemon from before 0.9 never does: that daemon would ignore the field and make a plain fork. The `FORKED` marker of a rerun fork is on its first live step and says "with the program run again"; a fork that diverged before its step has none.
- [x] **PR 5: `tether eval --rerun`.** Scope: `tether eval <suite> --rerun -- <command>` reruns the program against each recording in the suite as PR 1 does, with the suite's assertions evaluated on each new trace as today, and two columns added to the table and the `--json`: `matched_through` (the last step answered from the recording) and `diverged_at` (the step and the message that differed, or empty); a task that diverges is not a failure by itself, since a changed agent is supposed to ask differently somewhere, but an assertion that fails after a divergence is reported with the divergence beside it so the reader can tell a regression from a rewrite. Runs in parallel as `eval` does, one daemon per task. Touches `crates/tether-cli` (eval), `docs/evals.md` or the eval section of the guide. Depends on PR 1. Done when: a test suite of three fake-provider recordings is rerun against an unchanged program and all three show `matched_through` at their last step; the program changed at its second request shows all three diverged at 2 with the same message named; the JSON has both fields; `examples/replays` has a `--rerun` line in its README that works against its twenty recordings, or the README says why its agent is not rerunnable and the example gains a recordable one. As built (#151): `eval` has never run its tasks in parallel, so `--rerun` does not either: the tasks run one after another against one daemon in the output directory. The same command is started for every recording, so it is told which task it is on in `TETHER_EVAL_TASK`, the name of the task's trace file, and what it prints goes to `<task>.log` beside the new trace. A task whose program leaves its recording is stopped there, as `tether rerun` stops it, and is reported as `diverged`: a third status, neither passed nor failed, that does not change the exit code, since half a run cannot be held to what is asserted of a whole one. `--live-after-divergence` carries such a task on against the model, and then it is judged, with the divergence printed beside any failure. `--system` and `--model` are refused with `--rerun`. `examples/replays` was rerunnable as it stood: `demo.py` now leaves its twenty recordings packed as a suite and `agent.py` is its agent on its own.
- [x] **PR 6: docs and the demo.** Scope: `docs/REPLAY.md` gets a "Re-running the agent" section and loses the "not built" paragraph; `docs/wrapping-your-agent.md` gets "Making an agent rerunnable" (ask the same questions in the same order; read time and randomness from the run, which the SDK exposes; what to do with a directory listing); `docs/steering.md` updated for both kinds of fork; `docs/ARCHITECTURE.md` "Checkpoint, resume, replay" gains rerun; `scripts/cli_docs.py` current for `rerun`, `fork --rerun` and `eval --rerun`; the demo recording `docs/media/reruns.gif` from `examples/steers` as the demo above describes, with a line in the README; `CHANGELOG` entries for the phase. Depends on PR 5. Done when: `mdbook build` passes, the recording exists and shows the divergence message, the note at step 3 and the eval table, and `tether inspect` on the demo traces shows `parent.mode = "rerun"` on both the rerun and the fork. As built (#152): `docs/REPLAY.md` had its "Re-running the agent" section and `docs/steering.md` both kinds of fork from PRs 1 to 3, so this PR added `eval --rerun` to the first and the recording to the second. The SDK has no clock or random source to read from the run, so "Making an agent rerunnable" does not say it has: it says to keep time and randomness out of what goes to the model or to get them through a tool, whose result is recorded. The steers agent had no line of its own that reaches a request, so it gained one (`REVIEW`, the file it asks the model to look over at step 4), a `--policy` flag, and `whole.toml`, a budget the run fits in, since a rerun wants a recording that finished. The recording is rendered by `examples/steers/reruns.tape`, in copies of the two examples under `/tmp/tether-reruns`. Found while rendering it and fixed here: `eval --rerun` in a directory too deep for the daemon's socket failed every task.

Not in this phase: rerun of `--endpoint` runs, with or without a tool hook
(their tools would run again for real), and of `model_only` runs; rerun of
a plain fork (its trace is by reference and its live half was Tether's
loop, so there is no program's trace to retrace); a queue in the relay
(decision 13); `ask` for `tether.*` calls (`ask_unsupported` stands);
Firecracker (v1.0).

## Then: v1.0

v1.0 "it isolates": Firecracker, and the stability promise (trace schema,
`tether.toml`, CLI, SDK surface, `v1` proto package). The plugin API (#41)
moves to 1.x: freeze the rule language first, watch what people cannot
express, then add the escape hatch. The Firecracker design constraints from
#40 (restore reseeding, snapshot compatibility metadata, block-image
workspaces, tap plus host filtering) are part of it. The checklist is
written when v0.9 ships.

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
