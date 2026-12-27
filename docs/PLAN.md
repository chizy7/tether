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
| v1.0 it isolates | after 0.8 | Firecracker backend, stability promise (trace, policy file, CLI, SDKs), plugin API deferred to 1.x | Untrusted agent runs in a microVM with the same trace |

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

## v0.8 checklist: it steers

Why this phase: v0.7 lets a phone watch a run and answer its asks. Every
other thing a person wants to do to a running agent is still "halt it and
start over": give it more money, tell it something, try the last three steps
a different way. v0.8 adds those three, each as an event in the trace so
replay and diff see them, and each through policy so a phone cannot do what
the policy file would not let a terminal do. The designs were agreed on
2026-12-05 and are in [REMOTE.md](REMOTE.md) under "v0.8"; this list
is the build order. Each item is one PR. Two items add an event type and
stop for sign-off before any code; the stop is written on the item.

One thing the designs left open, settled here. A fork's live half is
Tether's own plain loop over the model and the sandbox tools, the one
`--live-after-divergence` and `tether resume` already use, because the
agent's program is not re-run (see [REPLAY.md](REPLAY.md), "Carry on
live"). That loop cannot pick up a steering note without the note being
spliced into a model request, which is injection and rule 5 forbids it. So
a note is delivered only where an agent asks for it, through the SDK, and
the demo in the phases table is split in two: steer a live SDK run; fork a
recorded one. Re-running the agent's own program against the recording,
which would let a fork be steered, is listed under "not in this phase".

Demo that closes the phase: `raw-loop-py` running under the daemon; from
the phone, a note is posted and the agent's next step shows it was read; the
budget is raised from the phone before the run would have halted, and
`tether inspect` shows `budget.amend` with the device and signature and the
`policy.decision` that let it through; the same run is forked from step 3
under a `max_usd` half the original and runs on to a halt; `tether diff
parent child` shows where they part.

- [x] **PR 1: `budget.amend`. Stop and ask before this one:** it adds an event type. The proposal to approve: `budget.amend` with `data = {field, from, to, by, device, signature, signature_alg, note}` where `field` is one of `max_tokens`, `max_usd`, `max_wall_secs`, `max_tool_calls` and `by` is `operator` or `link:<device>` as `policy.answer` has it; the `signature` is over the `SignedBytes` of kind `amend` (bytes in `REMOTE.md`, vectors in PR 4). Scope: the amend goes through policy as a call named `tether.budget.amend` with arguments `{field, to}`, so a `[[rule]]` matches it as `tool = "tether.budget.amend"` or the whole virtual server `tether`, and its `policy.decision` (and `policy.ask` and `policy.answer`, if a rule says `ask`) is recorded before the amend like any tool; only an `allow` writes the event. The engine takes the latest amend for a field as that field's limit; a limit lowered below what is already used halts the run on the next `budget.tick` with the field's name as the reason, which is the existing path. `AmendBudget(run_id, field, to, note, device, signature, signature_alg)` RPC takes the operator credential only: a run's own `answer_token` is refused with `PERMISSION_DENIED`, because an agent must not be able to raise its own budget. `tether budget amend <run> --max-usd 40 [--note]` on the CLI. Replay reads amends from the trace at their seq; `replay --policy` re-evaluates the decision, and an amend the new policy refuses is dropped, so `diff --decisions` shows the run halting where the recording did not. Touches `crates/tether-types` (the event; a test in `tests/`), `crates/tether-policy` (amend as a call, latest-wins limits), `crates/tether-core` (apply, replay), `crates/tetherd`, `proto/tether.proto`, `crates/tether-cli`, `docs/TRACE_FORMAT.md` and `docs/policy-reference.md` in the same PR; `crates/tether-trace/tests/compat.rs` must pass untouched. Depends on nothing. Done when: a test with `max_usd = 0.01` and a priced fake model raises it to `1.00` with the operator token and the run finishes past the old limit; a test lowers `max_tool_calls` below the count already used and the next tick halts with reason `max_tool_calls`; a test with `deny` on `tether.budget.amend` records the `policy.decision` and no `budget.amend`, and the run halts at the original limit; a test calls `AmendBudget` with the run's `answer_token` and gets `PERMISSION_DENIED`; `tether replay` of the first test's trace reproduces the finish; `tether replay --policy` with the deny rule, then `tether diff --decisions`, names the amend as the decision that flipped; `tether inspect` shows `field`, `from`, `to` and `by`, and `device` and `note` when a device amended with a note. As built, where the proposal was changed on approval: with no rule a `tether.*` call is `allow` and not `ask`, since it comes from the operator credential and never from the agent; a rule that says `ask` refuses the amend with a `deny` whose reason starts `ask_unsupported`, and there is no `policy.ask` (a wait that does not block the run is left for when someone needs it); the amend is a `tool.call` on the reserved server `tether` that counts toward no `max_tool_calls` and that `tether eval`, the viewer and the link's summaries do not take for a tool call of the agent's; a refused amend's `tool.result` says who asked; `to` is never null; `AmendBudget` on a halted run is `FAILED_PRECONDITION`; the `signature` is stored and not checked until PR 4.
- [x] **PR 2: the steering channel. Stop and ask before this one:** it adds event types. Approved 2026-12-22 as two types, as every pair in the trace is two: `steer.note`, written when a note is posted, with `data = {id, text, by, device?, signature?, signature_alg?}`, and `steer.read`, written when the agent takes its notes, with `data = {ids: [...]}`, so the trace holds both who said what and what the agent saw, and replay can give `run.steer()` back the same notes at the same point (rule 4: the read is a boundary). Scope: the run keeps posted-and-not-read notes in memory and rebuilds them from the trace on resume (rule 1), as every `steer.note` whose id no `steer.read` names; `Steer(run_id, text, note fields)` RPC takes the operator credential and goes through policy as `tether.steer` with `{text}`, default `allow` since a note is not a side effect, so a project that wants no notes from phones writes `deny` for `tether.steer`; `TakeSteers(run_id)` RPC takes the run's own token, as `Complete` does (not the `answer_token`, which is for `Answer` and nothing else), and returns the notes not yet handed over, writing one `steer.read`, or nothing when there are none; `run.steer()` in the Python SDK and `run.steer()` in the TypeScript SDK call it; `tether steer <run> "text"` on the CLI; a run takes notes only when its agent created it with `CreateRunRequest.steerable`, recorded as `run.created.data.steerable: true` and opt-in in both SDKs, so a `--endpoint` run answers `Steer` with `FAILED_PRECONDITION`, before policy and with nothing written, and so does a run the daemon is carrying on after a `Resume`, whose agent is gone (the `RunSummary.steerable` field the app greys the control by is PR 4). A note is at most 4096 bytes and never a blob. Replay brings a recorded posting back at its boundary, with its recorded id, and whoever replays takes the notes where a `steer.read` is recorded. Touches `crates/tether-types` (the events; a test), `crates/tether-core`, `crates/tetherd`, `proto/tether.proto`, `sdks/python`, `sdks/typescript`, `crates/tether-cli`, `crates/tether-link/src/summarize.rs` (the two event lines), `docs/TRACE_FORMAT.md`, `docs/wrapping-your-agent.md` (how a loop reads notes); `compat.rs` untouched. Depends on PR 1 for the `tether.*` virtual server and the signed fields in `data`, both of which it reuses. Done when: a test posts two notes, the agent calls `TakeSteers` once and gets both, the trace shows two `steer.note` events and one `steer.read` with both ids, and a second call returns nothing; a `tether-core` test leaves a run with a note nobody read, resumes it, and `take_steers()` on the resumed run returns that note and no note read before; a test with `deny` on `tether.steer` records the decision and the agent gets nothing; a test on a run not created steerable, which is what `tether run --endpoint` creates, gets `FAILED_PRECONDITION` with nothing written, and so does one on a run the daemon resumed; `tether replay` of the first test's trace gives the agent the same two notes at the same request; `examples/raw-loop-py --steer TEXT` prints the note it was given, and `examples/raw-loop` and `raw-loop-ts` do the same. As built, where the first proposal was changed on approval: two types and not one type with a `phase`; `TakeSteers` takes the run token; `steerable` is said at `CreateRun` because the daemon cannot otherwise tell an endpoint run from an SDK run; and the resume done-when is a `tether-core` test, because a resumed run is carried on by Tether's plain loop and has no agent to take a note.
- [x] **PR 3: fork.** Scope: `tether fork <run> --at <step> [--policy FILE] [--note TEXT]` writes a new trace under a new run id whose `run.created.data.parent = {run_id, step, seq, hash}` names the parent, the last event of the chosen step and the parent's chain hash at that seq; the child carries the parent's events to that seq by reference, not by copy, and `tether verify child.jsonl` opens the parent, checks the hash at `seq`, and fails if the parent is missing or differs; `tether pack child` includes the parent's lines to `seq` and their blobs, so a pack stands alone and rule 1 holds for anything that leaves the directory. After `seq` the child is `tether resume`'s live loop with the workspace rebuilt as `--live-after-divergence` rebuilds it, under the child's policy (the parent's when `--policy` is absent), with every budget counter starting from the parent's `budget.tick` at `seq` so a tighter `--policy` can halt it at once; a `--note` is posted as a `steer.note` on the child, which nothing will take (the plain loop is not an agent) but which the trace and the app show as the reason for the fork. A fork of a `model_only` run is refused (decision 7); a fork of a run with an `external` tool before `seq` gives those tools their recorded results, as replay does. `Fork(run_id, step, policy, note, signed fields)` RPC on the daemon, operator credential only, returns the child's `RunSummary`; the daemon needs a model key in its environment for the live half and says so clearly when it has none. `tether diff parent child` already works on two traces and needs only to treat the child's referenced prefix as equal, which it is by construction. The link fills `RunSummary.parent_run_id` and `parent_step` for a fork, which `remote.proto` already has, and works out a fork's step costs from its opening tick. Touches `crates/tether-core` (fork as resume at a chosen seq), `crates/tether-trace` (reference resolution in the reader, `verify`, `pack`), `crates/tether-cli`, `crates/tetherd`, `proto/tether.proto`, `crates/tether-link/src/summarize.rs`, `docs/TRACE_FORMAT.md` (the `parent` field: additive, inside `data`, no new type) and `docs/REPLAY.md` (a "Fork" section after "Carry on live"). Depends on PR 1 (budget counters from a tick, amends in the prefix honoured) and PR 2 (the note). Done when: a test forks a run of `examples/refuses` at step 1 (the `rm` is asked for in step 2) under a policy that allows `rm` and the child's trace shows the `rm` running where the parent's shows the deny, with `tether diff --decisions` naming it; a test forks at a step and `verify` passes on the child, then fails after one byte of the parent is changed; `pack` then `unpack` of a child into an empty directory and `verify` there passes; a test forks a `model_only` trace and is refused; a fork with `--policy` setting `max_usd` below the parent's spend at `seq` halts on its first tick; the link's end-to-end test shows `parent_run_id` and `parent_step` in the fork's `RunSummary` as a phone lists it, and a `summarize` test shows a fork's first step costing what the fork spent in it. As built, where the scope was changed: `--at N` keeps steps 1 to N and goes live at N + 1, so the done-when forks `refuses` at step 1 and not 2; the `FORKED` marker is in PR 4, since `Marker.Kind` is on the wire and an enum value is an addition to it, as `AMENDED` was; the fork opens with a `run.state` of `running` and the reason `forked`, a `budget.tick` and a `checkpoint`, all at the kept step, so a resume of a fork never goes back past its start; the fork's trace sits beside the parent's and the parent's is named for its run, which is how the reference is found; a run that made calls to its agent's own tools is refused like a `model_only` one; a step the run is still in is not forked at; `tether replay` of a fork is refused for now and the viewer shows a fork's own events only; `tether fork --script` stands in for the model as in `tether run`; the `signature` on `Fork` is stored on the note and not checked until PR 4, and a `Fork` with no note records no device.
- [x] **PR 4: `remote.proto` 0.3.0 and the vectors.** Scope: the four reserved arms filled, `Fork = 20`, `AmendBudget = 21`, `Launch = 22`, `Steer = 23`, with their messages; `Steer`, `AmendBudget` and `Fork` are signed like `Answer`, with `SignedBytes` kinds `steer`, `amend`, `fork` and `launch` specified in `REMOTE.md` beside the three that exist, nonce and `issued_at` rules as for `Halt`; `RunSummary.steerable` and `RunSummary.forkable` (`model_only` is not the same thing as either); `Marker.Kind` gains `AMENDED = 6`, which the link's `summarize` puts on the step an amend landed in, and `FORKED = 7`, which it puts on a fork's first live step (both `derived = true`, no `ext.*` writer, decision 6; left out of PRs 1 and 3 because an enum value is an addition to the wire); `RunStateKind` unchanged; `Launch` is in the proto now so the app builds against one tag, and the link answers it `UNIMPLEMENTED` until PR 5. `tether-link` wires each frame to the daemon RPC from PRs 1 to 3 and checks the signature as it does for `Answer`. `proto/remote-vectors.json` gains the four kinds under both algorithms, and the session vectors gain one forward-compat entry per new frame. Touches `proto/remote.proto`, `docs/REMOTE.md` (the block, byte for byte; the signed-bytes section; "Later: v0.8" rewritten as shipped), `proto/remote-vectors.json`, `proto/session-vectors.json`, `crates/tether-link`. `relay.proto` does not change. Depends on PRs 1 to 3. Done when: `scripts/check_proto_docs.py` passes; the `swift-protobuf` CI step passes; the link's end-to-end test is extended so the phone stub posts a note that the test agent reads, amends a budget, forks at a step and gets the child's summary with `parent_run_id` set, each with a P-256 signature the trace then shows; a replayed `Steer` gets `UNAUTHORIZED`; an `Answer` from a 0.2 phone stub still works against the 0.3 link. **Tag `remote-proto/v0.2.6` on the merge commit the same day**, and the app repins. As built, where the scope was changed (decision 28 in `REMOTE.md`): the phone's `Fork` has no policy field, since the link has no request that edits policy, and its note is required, since the note is the event that records the device; `AmendBudget.to` is an `int64`, millionths of a dollar for `max_usd`, so nothing signed is a float; the answers are `SteerResult`, `AmendResult` and a `RunSummary` as `forked` (and `launched`, for PR 5), with a refusal by policy as a result and not an error; `Error.Code` gains `FAILED_PRECONDITION = 8` for a run that cannot take the request, with the daemon's words; `Launch` is answered `UNSUPPORTED`, which exists and means it, and not a new `UNIMPLEMENTED`; the nonce of a steering request is spent once its signature holds, as a `Halt`'s is; `steerable` and `forkable` are derived by the link from the trace and are hints, the daemon decides; the session vectors keep their recorded 0.2.1 `Hello`, so no sealed byte of them changed, and the four new entries are `Request`s as a newer phone sends them.
- [x] **PR 5: launch specs.** Scope: `[[agent]]` tables in `tether.toml` with `name`, `command`, `args`, `cwd`, `policy`, `provider`, unknown keys an error as everywhere in the file; `tether agents` lists them; `Launch(name, task)` on the daemon, operator credential only, through policy as `tether.launch` with `{name}` and default `ask`, does what `tether run --policy <policy> -- <command> <args>` does with `task` in the program's environment as `TETHER_TASK` and nowhere else: the command line comes from the file, and nothing the phone sends is spliced into it (decision 9). The run's `run.created` records `launched_from = {agent: name, task_sha256}` and not the task text, which the program may treat as private; `tether-link` serves the `Launch` frame from PR 4 and lists the specs in `HelloAck.projects[].agents`, a repeated field added here as `remote.proto` 0.3.1, tagged `remote-proto/v0.2.7`. Touches `crates/tether-policy` (config parsing), `crates/tetherd`, `crates/tether-cli`, `crates/tether-link`, `proto/remote.proto` and its block in `REMOTE.md`, `docs/policy-reference.md` (the `[[agent]]` table). Depends on PR 4. Done when: a test launches a spec with a `TETHER_TASK` that the fake-scripted agent echoes into a `write_file`, and the trace shows the file written, `launched_from` set and no task text in `run.created`; a test with `deny` on `tether.launch` records the decision and starts nothing; a test sends a `task` containing shell metacharacters and the program's `argv` is byte for byte the file's; the link test launches from the phone stub and tails the new run. **This is the first cut if the phase runs long**: the demo does not use it, and it can ship as 0.8.1. As built, where the scope was changed (decision 29 in `REMOTE.md`): the daemon makes the run and then starts the program, as `tether run --endpoint` does and not as plain `tether run -- <command>` does, because the launch has to be decided by the run's policy before anything starts, `run.created` has to carry `launched_from`, and the phone has to be told the run's id; a program written with an SDK takes that run through the new `Attach` RPC when it finds `TETHER_ATTACH`, in both SDKs, and makes no second one; with no rule `tether.launch` is allowed, as `tether.budget.amend` and `tether.steer` are, and a rule that says `ask` refuses it, so the default is not `ask`: writing the table is the opt-in and a `deny` switches it off; a refused launch is a finished run whose `run.state` says `launch refused`, and `Launch` on the phone is answered with that run's summary either way; the table gained `script`, `reports_tools` and `steerable`; `launched_from` also has `by`, and the device and its signature when a phone launched it; the program is given none of the provider keys the daemon holds, its output goes to `<run>.log`, and one still going five seconds after its run halted is stopped; `tether launch <name> --task TEXT` was added beside `tether agents`, so the feature can be used and checked without a phone; `remote.proto` is 0.4.0 and not 0.3.1, since `Project.agents` adds to the wire and the rule in "Versions and tags" bumps the second number for that, and the tag is `remote-proto/v0.2.7` as planned; the link starts no daemon, so a project whose daemon is down answers `DAEMON_OFFLINE`.
- [x] **PR 6: docs and the demo.** Scope: a docs page `docs/steering.md` ("Steering a run": notes, amends, forks, what each records, what a phone can and cannot do, and the plain-loop limit on forks, said plainly), linked from `SUMMARY.md`, `remote-phone.md` and `wrapping-your-agent.md`; `REPLAY.md` and `TRACE_FORMAT.md` cross-checked against what shipped; `scripts/cli_docs.py` current for `fork`, `steer`, `budget amend` and `agents`; the demo recording under `docs/media/` (the simulator on the loopback relay is fine, as for v0.7, and the recording says so); `CHANGELOG` entries for the phase. Depends on PR 5, or PR 4 if PR 5 is cut. Done when: `mdbook build` passes, the recording exists, and `tether inspect` on the demo's two traces shows `steer.note`, `budget.amend` and `parent` where the recording shows them being made. As built: the recording is `docs/media/steers.gif`, made from a new example, `examples/steers`, and it is typed at a terminal with the operator credential and not sent from a phone, because the app has no screens for steering yet; the page and the example say so. So the recording shows `by operator` and no device or signature. A phone doing the same, with `by link:<device>` and the signature in `tether inspect`, is covered by the link's end-to-end tests against the stand-in phone, and a recording of the app replaces this one when the app can make it. The example is scripted and paced, not `raw-loop-py`, so that the run meets its budget at the same step every time; the fork is under half of the raised limit. The page also covers launch, since PR 5 was not cut.

Not in this phase: re-running the agent's own program against the
recording, so that a fork's live half is the agent and can be steered (the
"not built" item in `REPLAY.md`; it is the right next step after v0.8 and
would change what `Fork` means, so it waits for a design); fork of a
`model_only` run (decision 7); steering of `--endpoint` runs (decision 8); a
queue in the relay (decision 13); Firecracker (v1.0).

## Then: v1.0

v1.0 "it isolates": Firecracker, and the stability promise (trace schema,
`tether.toml`, CLI, SDK surface, `v1` proto package). The plugin API (#41)
moves to 1.x: freeze the rule language first, watch what people cannot
express, then add the escape hatch. The Firecracker design constraints from
#40 (restore reseeding, snapshot compatibility metadata, block-image
workspaces, tap plus host filtering) are part of it.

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
