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
| v0.8 it steers | after 0.7 | Fork, steering channel, budget amend, launch spec (designs agreed, see `REMOTE.md`) | A run forked from a step on the phone with a note the agent picks up |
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

0.4.1 was a correction and not a phase: the docs and package keywords had
said Tether connected to MCP servers before any client existed. v0.5 built
the client.

## v0.7 checklist: it reaches you

Why this phase: a closed iOS app (`tether-apps`, separate repo) will watch
runs, answer asks, scrub steps and later fork, through an open bridge crate
in this workspace. The app is built against a mock and is blocked on this
repo. The design, both protocols, the signed-bytes specification, the push
encryption and the fifteen decisions behind them are in
[REMOTE.md](REMOTE.md); this list is the build order. Each item is one PR.
The proto files are created from the text in `REMOTE.md`; a difference
between the two is a bug.

Demo that closes the phase: a run started with `tether run -- agent` on a
laptop; the phone paired by QR; the scrubber filling from one `TailAck`; an
ask arriving as a push; the answer given on the phone; `tether inspect`
showing `policy.answer` with `link:<device>` and the signature.

- [x] **PR 1: daemon listing and resume of a tail.** Scope: `ListRuns` RPC (live runs from memory, finished ones from the trace directory, one summary each from `run.created`, the last `run.state` and the last `budget.tick`); `EventsRequest` with `from_seq` (`RunRef` stays for `Halt`); `--idle-secs 0` means never exit. Touches `proto/tether.proto`, `crates/tetherd`, `crates/tether-cli` (the `daemon` subcommand help). Depends on nothing. Done when: `cargo test -p tetherd` has a test that creates two runs, finishes one, and `ListRuns` returns both with the right states; a test opens `Events` with `from_seq = N` and the first event received has `seq == N`; `tetherd --idle-secs 0` is still serving after `DEFAULT_IDLE` with no run, checked by a test with a short idle.
- [x] **PR 2: operator credential, `Resume` RPC, answer note. Stop and ask before this one:** it adds fields to `policy.answer` inside `data` (`device`, `signature`, `signature_alg`, `note`, optional, additive, envelope unchanged) and must update `TRACE_FORMAT.md` in the same PR; say so in the PR description. Scope: the daemon writes `<dir>/operator.token` (0600) at start; `Answer`, `Halt` and `Resume` accept it for any run; with it, `AskAnswer.answered_by` is honoured as `link:<device_id>` and `AskAnswer.device`, `signature`, `signature_alg` and `note` pass through to the event; agent callers still cannot set `answered_by`; `Resume(run_id, answer?)` RPC does what `tether resume` does, answering first when `answer` is set; on a deny, `note` becomes part of the reason the agent sees. Touches `proto/tether.proto`, `crates/tetherd`, `crates/tether-core` (resume entry point, answer note), `crates/tether-types` (none: the fields are JSON inside `data`), `docs/TRACE_FORMAT.md`, `crates/tether-trace/tests/compat.rs` must still pass. Depends on PR 1. Done when: a test answers an ask with the operator token and `tether inspect` on the trace shows `policy.answer` with `answered_by = "link:test-device"` and the four fields; a test answers with the run's own `answer_token` and `answered_by` is still `"operator"`; a test halts a run by ask timeout, calls `Resume` with an inline deny and a note, and the trace shows the answer, the note in the tool result's error, and `run.state = running` with reason `resumed`; `compat.rs` passes untouched.
- [x] **PR 3: the two protocols and the vectors.** Scope: `proto/remote.proto` (0.2.0) and `proto/relay.proto` (0.1.0), byte for byte the blocks in `REMOTE.md`; `proto/remote-vectors.json` with, for each of `answer`, `halt` and `resume`, the input fields, the exact `SignedBytes` as hex, the SHA-256, and a signature under a fixed test key for each `SigningAlg` (keys in the file, test only); a CI job that compiles both protos with `prost-build` and with `swift-protobuf`'s `protoc-gen-swift` so the app's generator is checked here. Touches `proto/`, `.github/workflows/ci.yml`. Depends on the design in `REMOTE.md`. Done when: `cargo build -p tether-link` (an empty crate at this point is fine, see PR 4) compiles the protos; the `swift-protobuf` step passes in CI; a script `scripts/check_proto_docs.py` confirms each `.proto` equals its block in `REMOTE.md` and runs in CI. **Tag `remote-proto/v0.2.0` on the merge commit the same day**: `tether-apps` pins a submodule to it.
- [x] **PR 4: `tether-link`, the pure half.** Scope: the crate (`CLAUDE.md` pre-authorises it for this phase, so no stop-and-ask), with `summarize`, `blast` and `signing` as `REMOTE.md` describes them, and no network code. Fixture tests: the traces from `examples/refuses`, `examples/mcp-filesystem` and `examples/claude-agent-sdk` (recorded, checked in under `crates/tether-link/tests/fixtures/`) in, summaries out, with expected `kind`, `title`, cost and markers asserted; `signing` verified against `remote-vectors.json` for both algorithms. Touches `crates/tether-link`, `Cargo.toml` workspace members. Depends on PR 3. Done when: `cargo test -p tether-link` passes with at least one summary test per fixture and the vector tests; `cargo clippy --workspace --all-targets -- -D warnings` is clean.
- [x] **Check-in before PR 5.** Stop here and report: PR 5 needs a relay to talk to and the relay does not exist yet. PR 5 starts in loopback mode (`--relay ws://127.0.0.1:<port>` against a 200-line test relay in `crates/tether-link/tests/relay_stub.rs` that implements `relay.proto` routing and nothing else). Confirm that the app side has a relay endpoint or that loopback is what PR 5 ships with. Answered 2026-12-06: loopback.
- [x] **PR 5: `tether-link`, the connected half.** Scope: `daemon`, `session` (Noise `XX`, nonce issue and replay cache, signature checks), `push` (HPKE seal, per-device counter), `relay`, `pair` (QR, the typed six-digit code, `devices.json`), `main` (`serve`, `pair`, `devices`). Touches `crates/tether-link`. Depends on PRs 2 and 4 and the check-in. Done when: an integration test runs `tetherd --idle-secs 0`, the relay stub, `tether-link serve` and a phone stub (Rust, in the test) that pairs by typing the code, opens `WatchRuns` and a `Tail`, receives an `Ask` push, signs an `Answer` with the P-256 test key, and the trace then shows `policy.answer` with `link:<device>`; a second test lets the ask expire, resumes with an inline answer, and the run continues; a third test sends a replayed `Answer` and gets `UNAUTHORIZED`.
- [ ] **PR 6: docs and the demo.** Scope: a docs page `docs/remote-phone.md` ("Watching a run from your phone": pair, watch, answer, resume, what the phone can and cannot do, what the relay can see), linked from `SUMMARY.md` and `wrapping-your-agent.md`; `REMOTE.md` status line updated to shipped; the demo GIF under `docs/media/`; `CHANGELOG` entries for the phase. Depends on PR 5. Done when: `mdbook build` passes, `scripts/cli_docs.py` is current (`tether-link` is a separate binary, so add it to the script), and the demo recording exists. Status 2026-12-07: the docs half is in (the guide, the links, the command reference, the `REMOTE.md` status). The recording waits for the app and the hosted relay, which cannot pair with a real phone yet; this item stays open and v0.7 is not tagged until the demo exists.

Not in this phase: fork, steering, budget amend, launch (v0.8, designs in
`REMOTE.md`); Firecracker (v1.0).

## Later: v0.8 "it steers"

Designs agreed on 2026-12-05 and written in `REMOTE.md` under "Later":
Fork(run, step) on replay plus live; a steering channel the SDK exposes,
never injection (rule 5); `budget.amend` as a new event that passes policy;
decision markers derived only; `[[agent]]` launch specs with `TETHER_TASK`.
Two of those are new event types and stop-and-ask. No checklist until v0.7
ships and the app has used it.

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
