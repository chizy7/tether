# Changelog

What changed in each release of Tether, newest first. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Versions before 1.0 may break the command line and the SDKs between minor versions; the trace format on disk is frozen at v0 from 0.4.0 and is covered by a compatibility test.

## Unreleased

## v0.9.0 - 2026-12-30

"It reruns." Until now nothing in Tether started an agent's program a second time: `tether replay` reads the recorded requests out of a trace and makes them itself. `tether rerun` starts the program again and answers what it asks from a recording of an earlier run, at no cost and with no key, for as long as it asks what it asked then, and stops at the first request that differs, naming the message. Three things are built on it: `tether fork --rerun`, a fork whose live half is the agent itself, so it reads a note and its trace replays; `tether eval --rerun`, a regression test for the agent's code over a suite of recordings; and `Fork.rerun` for a paired phone (`remote.proto` 0.5.0). [Re-running the agent](https://github.com/chizy7/tether/blob/master/docs/REPLAY.md#re-running-the-agent) has the whole of it. Four things to know first. A rerun is only for a run whose tools Tether ran: a recording made through the model endpoint (`tether run --endpoint`), a `model_only` run, a plain fork and a resumed run are each refused with the reason, and no flag overrides that. The program has to ask the same questions in the same order, so a date in a prompt or a directory read by the program itself is a divergence; the SDKs have no clock or random source to give a recorded value back, and [Making an agent rerunnable](https://github.com/chizy7/tether/blob/master/docs/wrapping-your-agent.md#making-an-agent-rerunnable) says what to do instead. In `tether eval --rerun` a task whose program leaves its recording is `diverged`, neither passed nor failed, and does not change the exit code: a suite where every task diverges exits 0 with nothing judged, and says so. And a build before 0.9 does not know `parent.mode` and takes a rerun's trace for a fork's. The phone app and the hosted relay are still not released, so `Fork.rerun` is covered by `tether-link`'s tests against a stand-in phone, and `tether-link` is still not in the release archives: build it from source with `cargo build -p tether-link`.

### Added

- `tether rerun <run>.jsonl [--policy FILE] [--live-after-divergence] [--out PATH] [--script FILE] -- <command>` starts an agent's own program again and answers it from a recording of an earlier run of it, where `tether replay` makes the recorded requests itself and never starts the program. The daemon makes the run (new `Rerun` RPC, operator credential only) and the program takes it as a launched one does, through `TETHER_ATTACH`, so nothing changes in the Python or TypeScript SDK or in the agent: every `complete`, `call_tool` and `steer` gets what it got in the recorded run, with no provider called, no tool run and no key needed, for as long as the program asks what it asked then. A note or a budget amend in the recording is brought back at the same place. When the recording has given all it has, the next request is live, in a fresh workspace brought to where the recording left its own. When the program asks something else before that, the request is recorded and the run halts with the reason `diverged: model request 3 has no recorded response: message 4 of 5 differs from the recording`, and `tether rerun` prints that and exits 2; `--live-after-divergence` carries on live from there instead. The new trace is complete on its own and its `run.created` names the recording as `parent` with a new key, `mode: "rerun"` (`ForkParent.mode` in `tether-types`; absent on a fork, so no existing trace reads differently, and `verify`, `diff`, `pack` and `replay` never open the recording). A rerun is for a run whose tools Tether ran: a `model_only` recording, one whose program reported tools of its own (`tether run --endpoint`), a fork and a resumed run are each refused with the reason before anything is started, and no flag overrides that. A recorded answer to a policy ask is given again only to the call it was given for, and a recorded yes only to a call the recording also answers; any other ask goes to whoever is there now. While a rerun is on its recording, `tether steer` and `tether budget amend` are refused for it. A build before 0.9 does not know `mode` and takes a rerun's `parent` for a fork's. See "Reruns" in [TRACE_FORMAT.md](https://github.com/chizy7/tether/blob/master/docs/TRACE_FORMAT.md) (#142)
- `tether fork <run>.jsonl --at <step> --rerun [--note TEXT] [--policy FILE] -- <command>` makes the fork out of the agent's own program, run again: it is started as `tether rerun` starts it, answered from the recording to the end of the step at no cost, and from the step after it is the program that asks, live, where a plain fork is carried on by Tether's own loop. A `--note` is recorded at the fork point and the program's next `run.steer()` has it, so a fork can at last be told something its agent reads; a `--policy` holds from the fork point on, with the recording's own policy up to there and what the kept steps used counted against the new limits; and the run can be steered and amended once it is past that point. The fork's trace is complete on its own (`parent` has `mode: "rerun"` and the fork's step), so `tether replay` reads it, which it does not a plain fork's. The fork point is in that trace as a `run.state` of `running` with the reason `forked`, which carries the policy's text when one was given: no new event type, and `policy` on that marker is read as it is on a resume marker (`tether_trace::resumed::policies`). A program that asks something else before the end of the step has not reached the fork point: the run halts as `diverged`, nothing is forked and the command exits 2, never carried on live early. `tether diff <parent> <fork>` says where the two part and which step is the first live one. `tether fork` without `--rerun` is unchanged. On the daemon it is `Rerun` with `at_step` and `note`. See "Reruns" in [TRACE_FORMAT.md](https://github.com/chizy7/tether/blob/master/docs/TRACE_FORMAT.md) and [Steering a run](https://github.com/chizy7/tether/blob/master/docs/steering.md) (#143)
- `tether fork <run>.jsonl --at <step> --rerun [--task TEXT] [--config FILE]` with no command forks a run made by `tether launch` by having the daemon start its program again from the `[[agent]]` table the run was launched from, and waits for the fork to end. The trace has the task's SHA-256 and not its text, so the task is given again and checked against it: another task is refused, and none starts the program with an empty one. The fork records a launch of its own, put to its policy before the program is started, with who asked this time in `launched_from`. A run that was not launched, or whose table is gone from the file, is refused and says which; such a run is still forked with `--rerun -- <command>`. On the daemon it is `Fork` with `rerun`, `task` and `config_path`, for the operator credential as any fork, and `RunSummary.rerunnable` says which runs have a program to start. No event type is added (#144)
- `remote.proto` 0.5.0: a paired phone can fork a launched run with the agent's program run again. `Fork` gains `rerun` and `task`, and `RunSummary` gains `rerunnable` (launched, its `[[agent]]` table still in the project's file, its tools run by Tether) and `rerun`. Such a request is signed as a kind of its own, `fork_rerun`, with the task in it, so a plain fork's signature never starts a program; `fork` is byte for byte what it was and a phone from before 0.5 is served as before. A link from before 0.5 answers a rerun `UNAUTHORIZED` and makes no plain fork in its place. `tether-link` serves it, names the project's own `tether.toml` as where the table is, and marks the fork's first live step `FORKED`. `relay.proto` is unchanged. Tagged `remote-proto/v0.2.8` (#149)
- `tether eval <suite> --rerun [--live-after-divergence] -- <command>` checks the agent's code against a suite: the command is started once for each recording and answered from it as `tether rerun` does it, told its task in `TETHER_EVAL_TASK` (the name of the task's trace file), with what it prints in `<task>.log` beside the new trace, and the suite's assertions are read from the new trace as before. The table and `--json` gain `matched_through` (the last step the recording answered) and `diverged_at` (the step, and which message of the request differs). A task whose program leaves its recording is stopped there and reported as `diverged`, neither passed nor failed, and does not change the exit code; with `--live-after-divergence` it carries on against the model and is judged, and a failure is printed with the divergence beside it. A recording whose tools Tether did not run fails its task with the reason and the program is not started. `examples/replays` leaves its twenty recordings as a suite and has `agent.py` to rerun on it (#151)
- Docs and the demo for reruns: ["Making an agent rerunnable"](https://github.com/chizy7/tether/blob/master/docs/wrapping-your-agent.md#making-an-agent-rerunnable) in `docs/wrapping-your-agent.md` (ask the same questions in the same order, and what to do about time, randomness and a directory listing), a "Rerun" section in `docs/ARCHITECTURE.md`, `tether eval --rerun` in `docs/REPLAY.md`, and `docs/media/reruns.gif`, recorded from `examples/steers`, which gains `reruns.tape`, `whole.toml`, `skipped.json` and a "Run it again" walk-through; its `agent.py` takes `--policy` and asks the model to look over one file at its fourth step. (#152)

## v0.8.0 - 2026-12-27

"It steers." A person can now do more to a running agent than answer it and halt it: post it a note that it reads at its next step, change a budget limit before the run halts on it, fork a run from the end of any step, and start a program the policy file names. Each is done from the terminal or from a paired phone, goes through the run's policy, and is recorded in the trace with who did it. [Steering a run](https://github.com/chizy7/tether/blob/master/docs/steering.md) has the whole of it. Three things to know first. The recording in the docs is typed at a terminal with the operator credential and is not sent from a phone: the phone app and the hosted relay are still not released, and what a phone does is covered by `tether-link`'s tests against a stand-in phone, not by the recording. A rule that says `ask` for a note, an amend or a launch (`tether.steer`, `tether.budget.amend`, `tether.launch`) refuses it with a reason that starts `ask_unsupported`, since nobody can be asked about what a person is already doing by hand; write `allow` or `deny`. And a fork's trace cannot be replayed yet: `tether replay` refuses it, while `inspect`, `verify`, `diff`, `pack`, `resume` and a fork of the fork all work. `tether-link` is still not in the release archives: build it from source with `cargo build -p tether-link`.

### Added

- `tether budget amend <run-id> --max-usd 40 [--note TEXT]` (and `--max-tokens`, `--max-wall-secs`, `--max-tool-calls`) changes one budget limit of a run that is going, through the daemon's new `AmendBudget` RPC, which takes the operator credential only. The amend goes through policy as the call `tether.budget.amend`, allowed when no rule fits, and is recorded as a new `budget.amend` event with what the limit was, what it is and who changed it; replay applies it again where it was recorded, `replay --policy` decides on it again, and a resume under the same policy keeps it. `tether` is now a reserved MCP server id, so a policy with `[[mcp_server]] id = "tether"` is refused. A `--script` file can price its replies with `"usd_per_call"`. (#127)
- `tether steer <run-id> "text"` posts a note to the agent of a run that is going, through the daemon's new `Steer` RPC (operator credential only), and the agent reads its notes with `run.steer()` in the Python and TypeScript SDKs (`TakeSteers` on the daemon, `Run::take_steers` in `tether-core`). A note is a channel and never an injection: Tether puts it in no model request, and the loop decides where it goes. A run takes notes only when its agent creates it with `steerable=True` (`steerable: true` in TypeScript), recorded as `run.created.data.steerable`; a `tether run --endpoint` run and a resumed run refuse them with nothing recorded. A posting goes through policy as the call `tether.steer` (no rule means allow; an `ask` rule refuses it with `ask_unsupported`) and is recorded as the new `steer.note` event, or with its refusal; each reading is recorded as the new `steer.read` event, and an agent that asks and has none leaves no event. `tether replay` brings the notes back where the recording has them, a resume keeps the ones nobody read, and `tether inspect` shows both. A note is at most 4096 bytes. The three raw-loop examples read their notes; run one with `--steer TEXT`. (#131)
- `tether fork <run>.jsonl --at <step> [--policy FILE] [--note TEXT]` starts a new run from the end of a step of another, to try the rest of it under another policy or just again; the daemon has it as the `Fork` RPC, which takes the operator credential only and returns the fork's `RunSummary` with the new `parent_run_id` and `parent_step`. The fork has a run id and a trace of its own beside the parent's and keeps the parent's steps by reference: its `run.created` has a new `parent` field, `{run_id, step, seq, hash}`, `tether verify` on a fork checks the parent against it, and `tether pack` puts what it refers to in the tar. After the step it runs live as `tether resume` does, in a workspace rebuilt from the recorded calls, starting from what the parent had used of its budgets, so a `--policy` with a limit below that halts it at once. `tether diff <run> <fork>` compares the two as whole runs. A run whose agent ran its own tools cannot be forked, and `tether replay` of a fork is not supported yet. (#133)
- `remote.proto` 0.3.0: a paired phone can post a steering note (`Steer`), change a budget limit (`AmendBudget`) and fork a run (`Fork`), each signed by the device, checked by `tether-link` as a `Halt` is and recorded in the trace with the device and its signature; `Launch` is in the protocol and answered `UNSUPPORTED` until launch specs exist. `RunSummary` gains `steerable` and `forkable`, step markers gain `AMENDED` and `FORKED`, and `Error.Code` gains `FAILED_PRECONDITION`. `proto/remote-vectors.json` has vectors for the four new signed kinds and the session vectors one entry per new request; a phone built against 0.2 is served as before. Tagged `remote-proto/v0.2.6`. (#134)
- Launch specs: an `[[agent]]` table in `tether.toml` (`name`, `command`, `args`, `cwd`, `policy`, `provider`, `script`, `reports_tools`, `steerable`) names a program that can be started as a new run by name, with `tether launch <name> --task TEXT` or from a paired phone, and `tether agents` lists the tables. The command line is the file's and nothing a launch sends is put into it: the task reaches the program as `TETHER_TASK` and is not recorded, `run.created` has `launched_from` with the table's name, who launched it and the task's SHA-256. The launch goes through the new run's own policy first as the call `tether.launch`, and a refusal is a finished run with nothing started. The daemon has it as the `Launch` RPC (operator credential only) and gives the program its run, which the Python and TypeScript SDKs take through the new `Attach` RPC, so `Run()` in a launched program is the launched run; the program is given none of the provider keys the daemon holds. `remote.proto` 0.4.0 adds `HelloAck.projects[].agents` and `tether-link` now serves `Launch`, answering with the new run's summary. Tagged `remote-proto/v0.2.7`. (#135)
- A docs page, [Steering a run](https://github.com/chizy7/tether/blob/master/docs/steering.md), covers notes, budget amends, forks and launches together: what each does, what it records, what a paired phone can and cannot do, and that a fork is carried on by Tether's plain loop and not by the agent's program. The new `examples/steers` is a slow scripted agent with a budget it runs into, to steer, amend and fork by hand with no API key, and `docs/media/steers.gif` is recorded from it. (#136)

### Fixed

- `tether run -- <command>` and both SDKs now tell you when the daemon's socket path is too long and how to shorten it, without waiting for the daemon to start. (#122, thanks @Yurii201811)

## v0.7.0 - 2026-12-12

"It reaches you." A run can be watched, its asks answered and a halted run resumed from a paired phone, through the new `tether-link` program beside the daemon, and every `policy.answer` given that way records the device that signed it. The phone app and the hosted relay are built in a separate repository and are not released yet; [Watching a run from your phone](https://github.com/chizy7/tether/blob/master/docs/remote-phone.md) says what works today and how to try it on one machine. `tether-link` is not in the release archives: build it from source with `cargo build -p tether-link`.

### Added

- `proto/remote-session-vectors.json`: test vectors for the parts of the phone protocol that come before a signature, so an app can be built and tested with no link to talk to. It holds the QR code's text for a pairing offer, two whole Noise handshakes with fixed keys (one of them a pairing), the pairing code for several handshake hashes, frames sealed in both directions including one cut across two transport messages, and sealed pushes with the key that opens them. `scripts/remote_session_vectors.py` writes it from a second implementation of Noise and HPKE, and the link's tests reproduce it. No change to either protocol. (#109)
- `proto/remote-session-vectors.json` now has messages from a link newer than the reader, for an app to test what it does with values it does not know: a `RunSummary` whose `state` and `last_step.kind` are 42, an `Ask` whose `status` is 42, and a `SealedPush` whose kind is in a field this version does not have, also given sealed. The link's tests read all three without error. No change to either protocol. (#115)
- `proto/relay.proto` 0.2.0, two additions. A side that is unpaired is now told: the relay sends the other side of an `Unpair` a `PeerState` with the new `unpaired` field if it is connected, and a device missing from `RelayHelloAck.peers`, or `NOT_PAIRED` for an `Envelope` or a `Notify`, means the same. `tether-link` then stops reading from that phone and stops notifying it, and `tether-link devices` lists it as `unpaired`; its record and keys are kept, and the mark comes off by itself if the relay lists the phone again, so only `tether-link devices revoke` is permanent. And a relay of another major version is refused: the new error code `UNSUPPORTED_VERSION` is what a relay answers a client it does not serve, and `tether-link pair` and `serve` stop and say to update when the relay refuses them or answers hello with another major version. Only the first number of a version is compared. The loopback relay does both, and takes `--protocol-version` and `--no-version-check` to test a client against. `docs/REMOTE.md` now says how the two protocol files and the `remote-proto` tag are numbered, and gives the largest `Envelope.ciphertext` a relay passes on, 1,048,915 bytes, with what it answers to a larger one; `tether-link` answers a request with an error when the answer would not fit in a frame. (#116)
- `proto/relay.proto` 0.2.1, which adds nothing to the wire and settles four things a relay had to guess. A phone proves its device id with a secret it makes itself and sends in `RelayHello.token`: the relay stores its hash with the phone's first pairing, refuses any other token for that id with `UNAUTHORIZED` from then on, and forgets it when the phone's last pairing is removed. `RATE_LIMITED` means the frame was dropped and the connection kept, except after a hello, and `docs/REMOTE.md` says what a client does next for each kind of frame; `tether-link serve` now ends a session when the relay limits one of its envelopes, where before it carried on in a session the phone could no longer read. A relay that cannot read its store answers `UNKNOWN`, never `NOT_PAIRED`, and sends no `RelayHelloAck`. And an `Unpair` for a pairing that does not exist is answered `Empty` and tells nobody. The loopback relay checks a phone's token, so an app that sends none is refused by it. (#117)
- A guide, "Watching a run from your phone": pairing, serving, what a phone can and cannot do, what the trace records of a phone's answer and what the relay can see. The command reference now covers `tether-link` as well as `tether`. (#108)
- `tether-link`, a new binary: pair a phone, then let it watch runs, answer asks, halt a run and resume a halted one. `tether-link pair --relay <url>` prints a QR code and asks for the six digits the phone shows; `tether-link serve` dials out to the relay, follows each project's daemon and answers the paired phones over an end-to-end encrypted session (Noise `XX`) the relay cannot read; `tether-link devices` lists the paired devices and `devices revoke <id>` removes one while `serve` runs. An answer is checked against the device's signing key and a nonce issued for that ask before it reaches the daemon, a replayed one is refused, and the trace records it as `policy.answer` with `answered_by` `link:<device>` and the signature. A phone that is not connected gets a sealed push (HPKE) for an ask or a halted run. `proto/remote.proto` is 0.2.1 (`Packet`, `Push.pair`) and `proto/relay.proto` 0.1.1 (`Envelope.from_device`), both additive. There is no hosted relay yet: the tests run against a small one in the crate, and the binary is not in the release archives. (#103)
- A relay to test against on one machine: `cargo run -p tether-link --example loopback_relay` listens on `127.0.0.1:8787` (or `--listen`, with `--url` for the address a phone is told), routes between `tether-link` and a phone app, and prints what it sees, including each notification it was asked to send. It is the relay the link's tests use and is for testing only: no TLS, nothing kept, no push delivered. The guide has a section on it. (#111)
- `tether-link` can read a trace the way a phone will show it, with no network code yet. `summarize` turns a run's events into one summary per step (what kind of step it was, a title such as `Edit src/main.rs` or `Run cargo test`, what it cost, and markers for an ask, a denial, a cost spike or a checkpoint) and the detail of one step; `blast` estimates what a tool call would touch and whether it can be undone; `signing` builds the bytes a phone signs for `answer`, `halt` and `resume` and checks the signature, ECDSA P-256 or Ed25519, against `proto/remote-vectors.json`. All of it is derived from the trace and never written to it. Tested against recorded traces of three of the examples. (#101)
- `proto/remote.proto` 0.2.0 and `proto/relay.proto` 0.1.0: the two protocols a phone app speaks to watch runs, answer asks and resume halted runs, the first with `tether-link` and the second with the relay between them. Each file is the text of its block in `docs/REMOTE.md`, and CI fails when they differ, when either stops compiling with `prost` or with `swift-protobuf`, or when a vector no longer holds. `proto/remote-vectors.json` has test vectors for what a phone signs (`answer`, `halt`, `resume`): the fields, the exact bytes, their SHA-256, and a signature under a test key for ECDSA P-256 and for Ed25519. Nothing uses the protocols yet; the new `tether-link` crate holds only their generated types. (#98)
- An operator credential and a `Resume` RPC on the daemon, for what watches and answers runs it did not create. The daemon writes `operator.token` (mode 0600) beside its socket at start; a call carrying it as `x-tether-operator` can `Answer`, `Halt` and read `Events` of any run, and `Resume` a halted one, which the daemon then carries on itself as `tether resume` would. `policy.answer` gains four optional fields in `data`: `note`, from anyone who may answer, and `device`, `signature` and `signature_alg` for an answer a paired device signed, recorded with `answered_by` as `link:<device_id>`. On a deny the note is part of what the agent is told. `tether inspect` shows them. `Resume` can carry an answer to the ask the run halted on. No change to the envelope and no new event type; older readers ignore the fields. (#97)
- The daemon can be listed and left running: a `ListRuns` RPC returns one summary per run, for the runs the daemon holds and for the traces in its directory from runs it does not, each read from the trace (`run.created`, the last `run.state`, the last `budget.tick`); `Events` takes `from_seq`, so a tail that stopped at seq N picks up at N + 1 instead of reading the trace again; and `tetherd --idle-secs 0` (`TETHER_IDLE_SECS=0` for the daemon `tether run` starts) never exits by itself. The first piece of v0.7. No change to the trace. (#96)

### Fixed

- The daemon no longer refuses an answer that arrives the instant an ask appears. It started listening for the answer only after writing `policy.ask`, so a quick `Answer` could get "no ask is waiting"; it now listens first. Resuming a halted run the daemon holds could fail the same way, with "is being written by another process", when the resume came before the halted run had let go of its trace; the daemon now waits for that. (#110)

## v0.6.0 - 2026-11-29

"It replays anything." An agent that was never written for Tether is recorded by pointing it at Tether as its model provider, and a denied call is explained by the rule that decided it.

Update the `tether` binary and the SDK together. The daemon now refuses a call that does not carry its run's token, so a 0.5 SDK does not work with a 0.6 binary, nor a 0.6 SDK with a 0.5 binary.

### Added

- `tether resume <run> --policy new.toml`: carry a halted run on under another policy, a raised budget after a budget halt for instance. The trace records the change: the resume marker gains an optional `policy` field with the new policy file whole, and the run is held to it from that event on. `tether policy test`, `tether ui` and `tether diff` read the policy in force at each event. The MCP servers a run has cannot be changed this way. No change to the envelope and no new event type; older readers ignore the field. (#44, #84)
- `examples/claude-agent-sdk` and `examples/pi`: two agents that make their own model calls, each recorded and held to a policy through the model endpoint without being rewritten. The glue is one file each, under forty lines: tool hooks for the Claude Agent SDK, an extension for Pi. Both run with a scripted model and no key, and their traces replay. The README says again that Tether sits beside the Claude Agent SDK. (#83)
- `tether ui <run> --export`: the viewer and the trace as one static HTML file, `<run>.html` beside the trace or `--out`, that opens with no server and no network, so a run can be attached to an issue or posted. Stored content goes in up to `--inline-cap` bytes, smallest first, and a piece left out says where it is beside the trace. `--redact-messages` leaves out every model message, raw model response, system prompt and the run's outcome; tool calls and their results stay. Works with two traces and with `--at`. (#82)
- A decisions tab in `tether ui`: every policy decision of a run in one list, each with the call it is about, how an ask was answered and the rule that decided. With two runs the decisions that came out differently in the other run are first, with what the other run decided. A decision, or the call it is about, shows the rule's own lines from the policy recorded in the trace, and the whole recorded policy with those lines marked. `tether ui <run> --at <seq>` opens on one event. (#81)
- `tether diff <a> <b> --decisions`: every policy decision that differs between two traces, not only the first divergence. Each is shown with the call it is about and, on each side, the outcome, how an ask was answered, the rule that matched and the reason of a deny. Decisions only one of the runs made are listed apart. The exit status is unchanged. (#80)
- `tether policy test <run> --policy new.toml`: what a policy would have decided about every tool call in a recorded run, without running anything. One row per call with the recorded decision and its rule beside the new decision and its rule, the arguments and the new reason under each call whose decision changed, and exit status 1 when any did. `--json` prints one report for CI. Without `--policy` the trace's own policy is tried. (#79)
- Tether as the model endpoint: `tetherd` now also serves HTTP on a loopback port, answering `POST /v1/messages` (Anthropic shape) and `POST /v1/chat/completions` (OpenAI shape), so an agent that makes its own model calls is recorded by changing its base URL and nothing else. The request goes to the provider as the agent wrote it and the response comes back as the provider sent it, streamed as it arrives; the trace keeps the call as it keeps any other. `tether run --endpoint -- <command>` creates the run and sets `ANTHROPIC_BASE_URL` and `ANTHROPIC_API_KEY` (or the `OPENAI_` pair) for the command, with a per-run token in place of the key, which stays with Tether. An agent with a tool hook reports its own tools at `POST /v1/tool_calls` and `POST /v1/tool_results` (`--tool-hook`), so policy decides on them as `agent.<tool>` and the trace holds their results; without one the run is marked `model_only: true` in `run.created`. `tether replay` replays both kinds with no key and no agent. (#78)
- `tether eval --json`: the suite's results as one JSON report on standard output, for CI. Each task has its status, steps, cost, failed checks with their reasons, and where it first diverged from the recording; the report also has totals and the directory the new traces were written to. Exit codes are unchanged. (#64, thanks @brendanboyle87)
- `CODE_OF_CONDUCT.md`: the Contributor Covenant 3.0, with where to report a problem.

### Security

- A run now takes calls only with its token. Every gRPC call about a run (`Complete`, `CallTool`, `Finish`, `Halt`, `Events`) must carry the token `CreateRun` gave its creator, as `x-tether-run` metadata; a run id, which is easy to guess, is no longer enough to act on, stop or read a run. (#63, #85)
- Answering an ask takes a second secret. `CreateRun` also returns an answer token, `Answer` is refused without it and refused with the run token, and the trace records such an answer as `operator` and no longer as whatever name the caller gave. `tether run --endpoint` keeps the answer token from the command it runs, so an agent started that way cannot approve its own calls. (#63, #85)
- The daemon's socket is closed to other users from the moment it exists: it is bound inside a private directory, set to mode 0600 there, and then given its name. It used to be open to whatever the umask allowed between `bind` and `chmod`. (#60, #85)
- The daemon's directory and the directory traces go to are created with mode 0700 when Tether has to create them. A directory that already exists is left as it is. (#60, #85)

### Changed

- Both SDKs send the run's token with every call, so an SDK older than this daemon is refused with `UNAUTHENTICATED`; update the SDK and the binary together. `run.answer` no longer takes a name for who answered. `run.answer_token` (`run.answerToken`) and a module-level `answer` let something other than the agent approve a run's calls. (#63, #85)

### Fixed

- `tether replay` and `tether eval` held every model response's raw body and every stored tool result in memory at once, once for each event that named it, so a trace small on disk could need gigabytes to replay. A recording now holds its events and reads content as it hands it back: a trace of 150 responses naming one 8 MB body replays in about 45 MB, down from 1.3 GB. (#61, #84)
- The trace reader had no limit on the length of a line. It now reads a line only as far as the 1 MB an event may be and reports a longer one as malformed, so a file that is one endless line cannot exhaust memory. `tether unpack` no longer reads a whole tar into memory, and refuses a tar that holds the same entry twice. (#61, #84)
- GitHub releases had no release notes. The version headings in this file were written in a form the release tool could not read, so it published the install table alone. The 0.3.0, 0.4.0 and 0.5.0 releases now carry their notes.

## v0.5.0 - 2026-11-22

"It connects." Tether talks to external MCP servers.

### Added

- `[[mcp_server]]` tables in `tether.toml`: an MCP server over stdio (`command`, `args`, an `env` allowlist for the child beside `PATH`) or streamable HTTP (`url`, `headers`), with a `timeout_secs` for the handshake and for each call. Validated when the policy loads. A header value takes `${NAME}` from the environment, so a token is never written in the policy file, which every trace records.
- `tether-mcp::client::ExternalServer`: the MCP wire-protocol client, built on `rmcp` 3.x behind the `McpClient` trait. `initialize` with a check of the negotiated protocol version, `tools/list`, `tools/call`, timeouts, and a child process that stops with the run. A server that never answers `initialize` fails the run at start.
- `tether-mcp::Registry`: merges the built-in sandbox server with every configured server into the one tool list the agent sees. A name collision is exposed as `<server>__<tool>`; the sandbox keeps the bare name. Rules see every tool as `<server>.<tool>`.
- `run.created.mcp_servers`: each server's id, transport, negotiated protocol version and reported name. Inside `data`, so the frozen envelope is unchanged.
- Policy rules can match on `server`, so one rule covers a whole server.
- `tether tools [--policy] [--json]`: the merged tool list by server without starting a run.
- `examples/mcp-filesystem`: the demo against the reference filesystem server.
- The `rmcp` cargo feature on `tether-mcp` and `tether-core`, on by default. Without it a policy naming a server fails at start with a clear error.
- `tether resume`, and a replay or eval that goes live after leaving the recording, connect the servers the policy names, so the external tools work there too. A replay that stays on the recording connects nothing.
- `--trust-recorded-servers` on `replay`, `eval` and `resume`. A trace's recorded policy could name any command, so those commands start a server only from a `--policy` file or with this flag, and print what it runs first.
- `tether inspect` shows a call to an external server as `<server>.<tool>`.
- `SECURITY.md` says what an external MCP server can do: it is not sandboxed, and policy is the only check on it.

### Security

Found in a review of the whole codebase before this release.

- Tool arguments sent as a JSON list were run by the built-in tools but had no `argv` or `path` for a rule to match, so they passed every such rule. The built-in tools now take a JSON object only.
- `list_dir` checked no path and listed any directory on the machine. It is held to the workspace like the other file tools.
- A `deny` or `ask` on a `path` or command name now ignores letter case, and matches a path that climbs out with `..`. Both used to slip past.
- A `tool` pattern such as `fs.*` now covers a tool whose name has a `/`.
- A blob is checked against its hash and must be a plain file on every read. A trace directory could carry a blob that was a link to a local file, and `tether replay` would copy that file into its output.
- A crafted trace could crash `replay` and `eval`, or hang them for minutes through the pattern matcher. Both are fixed; matching no longer backtracks.
- Requests carrying credentials (model providers, HTTP MCP servers, OTLP export) no longer follow redirects.
- `tether inspect`, `tether tools` and the ask prompt show control characters as escapes, so a trace or a server cannot rewrite the terminal.
- The ask prompt shows `path` and `argv` first and says how much it cut, so a long `content` cannot hide what is being approved.
- The daemon removes only a socket at its socket path, never another file.

### Fixed

- `exec` with large input could hang for ever, past the time limit: input, output and the limit now run together.
- A command's process group is killed when it returns, not only when it times out, so background jobs do not outlive it.
- Output is capped at 4 MiB per stream and `read_file` at 16 MiB, so a command that prints without end cannot exhaust memory or disk.
- A trace is locked by its writer. `tether resume` on a run that was still alive wrote a second run into the same file and broke it for good.
- The trace is synced to disk at each checkpoint and on a halt, not only at the end.
- The daemon could shut down as idle while a run was being created, and its halt did nothing for a run left waiting on an ask.
- A run under the daemon whose agent crashed, or was killed, stayed in progress for ever and kept the daemon and its MCP servers alive. The daemon now halts a run with no call from its agent for `idle_timeout_secs` (`[budget]`, default 600, 0 for never); the run can be resumed. (#45)
- A second Ctrl-C exited `tether` but left the sandbox command it was running. The command and what it started are now killed first.
- A socket path too long for the system gets an error that says so.
- A dollar budget on a model with no price now warns that it cannot apply.

### Changed

- Every tool of an external server is `external = true`; replay returns the recorded result and starts nothing. Replay also carries the recorded `mcp_servers`, so a replayed `run.created` equals the original, including for a trace written before 0.5, which has none.
- Logging defaults to `info,rmcp=warn` and goes to stderr; `RUST_LOG` overrides it.
- `mcp` is back in the PyPI and npm package keywords, this time truthfully.

## v0.4.1 - 2026-11-22

Documentation and package metadata only. No code change.

### Fixed

- The README, `docs/ARCHITECTURE.md`, `CLAUDE.md`, and the `mcp` keyword on the PyPI and npm packages said Tether connects to MCP servers. It does not: the `McpClient` trait has one implementation, the built-in sandbox, in-process, and nothing speaks the MCP wire protocol. The docs now say what exists and mark the external-server client as planned. The work is tracked in #56 and is the whole of v0.5. (#57)

## v0.4.0 - 2026-11-21

"It evals." The launch release.

### Added

- `tether eval <suite>`: replays every recorded task in a directory and checks each against the assertions in its `eval.toml` (outcome text, step and cost limits, no refusals, tools called or not called, file contents). With `--system` or `--model` each task is asked again under the change. Reports pass, fail and cost per task. (#31)
- `tether replay --model`: replay a recording against a different model. (#31)
- `tether export otlp`: a trace as OpenTelemetry spans over OTLP/HTTP JSON, once or following a live run. Messages, tool arguments and tool results are not exported. (#32)
- TypeScript SDK, published to npm as `tether-agents`, and the `raw-loop-ts` example. (#33)
- `tether ui`: a trace viewer in the browser, served on this machine only. Shows the steps of a run, where policy refused or asked, and with two traces where they diverge. (#34)
- `examples/evals`: a suite of 20 recorded tasks and a prompt that fails some of them. (#35)
- `examples/openai-agents-sdk`: the OpenAI Agents SDK loop with its model and tool calls routed through Tether. (#36)
- `CONTRIBUTING.md`, `SECURITY.md`, this file, and issue and PR templates. (#37)
- `docs/REPLAY.md`: how replay works and where it stops working. (#39)

### Changed

- The trace schema is frozen at v0. A test reads traces written by 0.3.0, and a change to the format on disk now needs a version bump and a reader for the old version. (#30)
- The README is rewritten for a first-time reader, and its images moved to `docs/media`. (#38, #53)

### Removed

- The placeholder for a Claude Agent SDK example. That SDK makes its model calls itself and has no hook on them, so a run could not be recorded in full or replayed. (#36)

## v0.3.0 - 2026-11-21

"It replays." The first tagged release, and the first with binaries.

### Added

- `anthropic` model adapter with streaming, a price table, and the cost of each call recorded in `budget.tick`. (#15)
- `tether diff`: aligns two traces by step and reports where they diverge. (#16)
- Checkpoint events after each step, with the sandbox snapshot id. (#17)
- `tether replay`: runs a trace again, answered from the recording, with no network and no cost. Policy is evaluated again, so a changed policy can be tested against old runs. Timings are restored from the trace. (#18)
- `tether resume`: continues a halted or crashed run from its last checkpoint, appending to the same trace. (#19)
- `tether pack` and `tether unpack`: a trace and its blobs as one tar, which `inspect`, `verify`, `diff` and `replay` read in place. (#20)
- `tetherd`: a gRPC daemon on a Unix socket, started on demand, which is what the SDKs talk to. (#21)
- Python SDK, published to PyPI as `tether-agents`, and the `raw-loop-py` example. (#22, #26)
- `examples/replays`: records 20 tasks, changes the prompt, replays and compares. (#23)
- `openai_compat` model adapter for servers that speak OpenAI-style chat completions. (#24)
- Release binaries for macOS and Linux on arm64 and x86-64, and a one-line shell installer. (#25)

### Removed

- The unused `rusqlite` dependency. An index for long traces was measured and found unnecessary: `inspect` takes half a second on 100,000 events. (#27, #28)

## v0.2.0 - 2026-11-18

"It refuses." Not tagged; built from source only.

### Added

- Policy rules in TOML: allow, deny or ask, matched on tool name and arguments. The name of the rule that decided is recorded in `policy.decision`, and the policy itself in `run.created`. (#5, #6)
- Budgets, checked before every model and tool call, with a `budget.tick` event after each. (#7)
- `ask`: `tether run` puts the question to the terminal. An unanswered ask halts the run after a timeout, or denies if the rule says so. (#8)
- Kill switch: Ctrl-C or a `<run>.halt` file stops a run at the next event boundary. (#9)
- `process` sandbox: CPU time and open file limits, and on Linux a memory cap and a seccomp filter. (#10)
- `docker` sandbox backend, behind the `docker` cargo feature. (#11)
- `examples/refuses`: an agent tries `rm -rf` and is blocked. (#12)

## v0.1.0 - 2026-11-18

"It records." Not tagged; built from source only.

### Added

- The trace: one JSON event per line, a BLAKE3 hash chain over the events, and large payloads stored as content-addressed blobs.
- The run loop, with every model call and tool call recorded.
- `process` sandbox: commands run in a workspace with a cleared environment and a time limit.
- `fake` model adapter, which answers from a script, so tests need no API key.
- `tether run`, `tether inspect` and `tether verify`.
- `examples/raw-loop`: a small agent wrapped by Tether.
