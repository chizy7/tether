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
| v1.0 it isolates | after 0.6 | Firecracker backend, stability promise (trace, policy file, CLI, SDKs), plugin API deferred to 1.x | Untrusted agent runs in a microVM with the same trace |

The week numbers are the plan's sizes, not dates: the phases shipped faster
than that. Reassess after launch on stars, issues, and whether anyone besides
the maintainer has wrapped an agent with it.

## Shipped

What each release contains is in [CHANGELOG.md](../CHANGELOG.md). The
checklists the phases were built from are in this file's git history.

| Phase | Released | Demo |
| --- | --- | --- |
| v0.1 it records | 2026-11-18, untagged | [raw-loop](../examples/raw-loop) |
| v0.2 it refuses | 2026-11-18, untagged | [refuses](../examples/refuses) |
| v0.3 it replays | 2026-11-21, v0.3.0 | [replays](../examples/replays) |
| v0.4 it evals | 2026-11-22, v0.4.0 | [evals](../examples/evals) |
| v0.5 it connects | 2026-11-22, v0.5.0 | [mcp-filesystem](../examples/mcp-filesystem) |

0.4.1 was a correction and not a phase: the docs and package keywords had
said Tether connected to MCP servers before any client existed. v0.5 built
the client.

## v0.6 checklist: it replays anything

Why this phase: the launch thread asked about one thing, replay, and the two
questions in it were "can it show me the policy decision that changed" and
"does it hold the tool results too." Replay is the front door. Two things
stand between it and most people's agents: their loop makes its own model
calls (so Tether never sees them), and the answer to "what changed" is spread
over two commands. This phase fixes both. Firecracker waits; nobody asked.

Demo that closes the phase: an agent that was never written for Tether (the
Claude Agent SDK example, or Pi) runs with one `base_url` change and gets a
full trace; a tool call in it is denied; `tether policy test` names the rule,
shows what the previous policy would have decided, and `tether ui` opens on
that step. Then the whole run replays on a laptop with no key and no network.

Items in dependency order; each is one PR.

- [x] **Tether as the model endpoint** (#43). `tetherd` serves `/v1/messages` (Anthropic shape) and `/v1/chat/completions` (OpenAI shape) on localhost. A request is a `model.request` for the run named by a header or a per-run bearer token; policy runs; the configured upstream adapter answers; the response is recorded and returned unchanged, streaming included (collapsed in the trace as today). Tool calls the agent makes itself are still invisible, so the endpoint also accepts `POST /v1/tool_results` for frameworks with a tool hook, and the trace marks a run `model_only: true` when that hook is absent. Replay of a model-only run answers every request from the recording; that is enough for the Claude Agent SDK case
- [x] **`tether policy test <run> --policy new.toml`**: evaluate a policy against every call in a recording without running anything. One row per call: step, tool, recorded decision and rule, new decision and rule, changed or not. Exit 1 when any decision changes. Pure function over the trace; this is the one-screen answer to "which decision flipped." `--json` for CI
- [ ] **`tether diff --decisions`**: list every decision that differs between two traces, not only the first divergence, with the rule on each side. Reuses the pairing `diff` already does
- [ ] **Decisions in `tether ui`**: a decisions tab per run; with two runs, the flipped ones first; a denied call deep-links to the rule text in the recorded policy. `tether ui <run> --at <seq>` opens on an event
- [ ] **`tether ui --export <run>`**: the viewer and the trace in one static HTML file, blobs inlined up to a cap and the rest linked, so a run can be attached to an issue or posted. Messages redacted with `--redact-messages`, since most runs hold prompts people will not want public
- [ ] **Examples that use the endpoint**: `examples/claude-agent-sdk` comes back, pointed at `tetherd`, and the README sentence that was removed in 0.4 returns with it. `examples/pi` wraps a Pi agent the same way. Each under 40 lines of glue
- [ ] **Replay hardening from the 0.5 review**: #61 (hold each blob once, bound what the reader will read) and #44 (resume under a different policy), both of which the endpoint mode will exercise harder
- [ ] **Daemon security before more people point agents at it**: #60 (socket closed to other users from the start) and #63 (per-run secrets so an ask cannot be answered by just anyone). The endpoint mode makes `tetherd` the thing every agent talks to, so these stop being hygiene
- [ ] **Docs**: README leads with record, replay, diff; `REPLAY.md` gains a section on model-only runs and what they can and cannot replay; `TRACE_FORMAT.md` notes `model_only` inside `run.created.data` (no envelope change)
- [ ] **Demo**: GIF of the Claude Agent SDK example under Tether, a denied call, `policy test` naming the rule, `ui` on the step, replay offline

Not in this phase: Firecracker, the policy plugin API, anything hosted. The
hosted shape is now clear (a shared, steppable replay) and is written up in
the product notes, not here.

## Next after 0.6

v1.0 "it isolates": Firecracker, and the stability promise (trace schema,
`tether.toml`, CLI, SDK surface, `v1` proto package). The plugin API (#41)
moves to 1.x: freeze the rule language first, watch what people cannot
express, then add the escape hatch.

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
