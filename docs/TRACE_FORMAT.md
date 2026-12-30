# Tether trace format, schema v0

Status: v0, frozen 2026-11-21. Release v0.3.0 was the first to write it. See
Compatibility at the end for what the freeze promises.

## Files

```
<run>.jsonl                          one Event per line, append-only, UTF-8
<run>.blobs/blake3/<ab>/<full hex>   content-addressed payloads over 32 KB
```

`tether pack <run>` bundles both into one tar, `<run>.tar`:

```
<run>.jsonl
<run>.blobs/blake3/<ab>/<full hex>   only the blobs the trace refers to
```

A plain ustar/GNU tar, uncompressed, regular files only, trace first and
blobs in hash order, with zeroed times and owners so that packing is
deterministic. A pack holds exactly one run. `inspect`, `verify`, `diff`
and `replay` accept either form; `resume` and `fork` need the unpacked form.

The pack of a [fork](#forks) holds what the fork refers to as well, so that
it stands alone. After the fork's own entries come, for each run it was
forked from, the nearest first:

```
<parent>.jsonl                          its lines up to the seq referred to
<parent>.blobs/blake3/<ab>/<full hex>   only the blobs those lines refer to
```

The first `.jsonl` in a pack is the trace that was packed.

## Envelope

Every line is one JSON object with these fields, in this order:

| Field | Type | Meaning |
| --- | --- | --- |
| `v` | integer | Schema version. `0`. |
| `run` | string | Run id. |
| `seq` | integer | Dense, starts at 0, increments by exactly 1. |
| `ts` | RFC 3339 string | Wall clock at write time, UTC. |
| `step` | integer | Agent turn this event belongs to. |
| `agent` | string | Emitting agent. `"main"` for single-agent runs. |
| `parent` | integer, optional | `seq` of the request this event answers. |
| `hash` | string | `blake3:<hex>`. See Hash chain. |
| `type` | string | Event type. See below. |
| `data` | object | Type-specific payload. |

Example:

```json
{"v":0,"run":"run_01J...","seq":42,"ts":"2026-11-17T19:47:03.118Z","step":7,"agent":"main","parent":41,"hash":"blake3:...","type":"tool.call","data":{}}
```

## Hash chain

`hash` is BLAKE3 over the canonical JSON encoding of the event with its own
`hash` field replaced by the previous event's `hash` (empty string for
`seq = 0`). Canonical means: keys in the order above, no whitespace, UTF-8. The trailing
newline is not hashed.

A verifier hashes the bytes of the line as written, swapping only the `hash`
value, and does not re-serialize the event. A line that is not in canonical
form therefore fails verification. `tether verify` recomputes the chain, then
checks that every referenced blob exists and still matches its hash.

## Blobs

A payload larger than 32 KB (`INLINE_LIMIT`) is written to the blob store and
the event carries `{"blob":"blake3:<hex>","bytes":N}` in its place. `bytes` is
the size of the blob. A blob is opaque bytes; a JSON payload is stored as its
compact JSON encoding.

An inline payload that itself has the shape `{"blob": string, "bytes": integer}`
would be indistinguishable from a reference, so a writer spills it to a blob
whatever its size.

Model message history is content-addressed **per message**: `model.request.data.messages`
is a list of blob hashes, one per message. A step adds one new blob; the
history is never copied.

## Event types

| `type` | `data` |
| --- | --- |
| `run.created` | agent id, model config, `policy` (the full text of the policy TOML as one string, byte for byte; null when the policy did not come from a file), `sandbox` (`{"backend": "process"}` or the like; null when the run has no sandbox), merged tool list (each entry with its `server` and `external`), `model_only` (from 0.6: `true` for a run whose agent ran its own tools and reported none of them, so the trace holds its model calls alone; absent otherwise), `steerable` (from 0.8: `true` for a run whose agent reads the [notes](#steering-notes) posted to it; absent otherwise), `parent` (from 0.8: `{run_id, step, seq, hash}` on a [fork](#forks), naming the run it was forked from, the last step and event of that run it keeps, and that run's chain hash at that event; from 0.9 also on a [rerun](#reruns), with `mode: "rerun"` beside the four, naming the recording it was answered from, which it does not carry; absent on every other run), `launched_from` (from 0.8: `{agent, task_sha256, by}` on a [launched run](#launched-runs), with `device`, `signature` and `signature_alg` when a paired device launched it; absent on every other run), `mcp_servers` (from 0.5: one entry per server behind the tool list, `{id, transport, protocol_version, server_name, server_version}`, where `transport` is `builtin`, `stdio` or `http`; absent in traces written before 0.5 and in their replays), schema version |
| `run.state` | `{state, reason}`; state is one of `created`, `running`, `suspended`, `halted`, `finished`. A [rerun](#reruns) whose program asked something its recording has no answer to is `halted` with a reason that starts `diverged: ` (from 0.9). On the marker of a resume that changed the policy, also `policy` (from 0.6: the full text of the policy file the run is held to from that event on). From 0.9 the fork marker of a [rerun that is a fork](#reruns) carries `policy` the same way when the fork was given one. Absent on every other `run.state` |
| `run.child` | `{child}` run id of a spawned sub-agent process |
| `run.finished` | outcome, totals, final budget |
| `model.request` | provider, model, `messages` (blob hashes), `tools`, params |
| `model.response` | `message` (blob hash), `tool_calls`, usage, `stop_reason` (the provider's word for why it stopped, such as `end_turn`, `tool_use`, `max_tokens`, `refusal`; absent when the adapter gives none), `latency_ms`, `ttft_ms`, `stream`, `provider_request_id`, `raw` (blob hash; the whole event stream when `stream` is true) |
| `tool.call` | id, name, server, arguments, `external` |
| `tool.result` | id, content (inline or blob), `is_error`, `duration_ms` |
| `policy.decision` | `subject` seq, `rule` (name of the rule that matched, null when none did), `decision` `{outcome: allow \| deny \| ask, ...}`, budget snapshot |
| `policy.ask` | `subject`, prompt |
| `policy.answer` | `subject`, `answered_by`, `allow`; from 0.7, each only when the answer had one: `note` (what the person answering wrote), and for an answer a paired device signed `device` (its id), `signature` (lowercase hex) and `signature_alg` (`ecdsa_p256_sha256` or `ed25519`) |
| `sandbox.exec` | command, cwd, env hash |
| `sandbox.exit` | exit code, stdout and stderr refs |
| `budget.tick` | tokens, usd, wall seconds, tool calls: used and limit (null limit means unlimited); after a priced model call also `price` `{usd, table}`, the cost of that call and the version of the pricing table it came from |
| `budget.amend` | From 0.8. One budget limit changed while the run was going: `field` (the `[budget]` key: `max_tokens`, `max_usd`, `max_wall_secs` or `max_tool_calls`), `from` (the limit before, null when there was none), `to` (the limit from here on, never null), `by` (`operator`, or `link:<device_id>` for a paired device); each only when the amend had one: `note` (what whoever amended wrote), and for a device `device` (its id), `signature` (lowercase hex) and `signature_alg`, as on `policy.answer`. Its `parent` is the `tool.call` that asked for it |
| `steer.note` | From 0.8. A note posted to the run for its agent to read: `id` (the id of its `tool.call`, of Tether's making, `steer-<ms>-<n>`), `text` (what the person wrote, at most 4096 bytes of UTF-8, always inline), `by` (`operator`, or `link:<device_id>` for a paired device); and only for a device, `device` (its id), `signature` (lowercase hex) and `signature_alg`, as on `policy.answer`. Its `parent` is the `tool.call` that posted it |
| `steer.read` | From 0.8. The agent took its notes: `ids`, the `id` of each `steer.note` it was handed in that take, oldest first, never empty. The text is not repeated. No `parent` |
| `checkpoint` | `step` (the step just completed), `snapshot` (the sandbox backend's snapshot id, null when it cannot snapshot) |
| `nondeterminism` | clock reads, random seeds, env lookups |
| `ext.*` | anything; ignored by replay and diff |

## Ordering guarantees

For every tool call the trace contains, in this order and with the same
`step`: `tool.call`, `policy.decision`, then `tool.result`. A `deny` still
produces a `tool.result` with `is_error: true` and the reason.

A call to a tool that was not listed in `run.created` is recorded the same
way, with an empty `server` and a `deny` decision.

A tool the agent runs itself, reported through the daemon's HTTP endpoint,
is a `tool.call` with the server `agent` and `external: true`. It is not in
the tool list of `run.created`, which holds the tools Tether offers. Its
events are the same four in the same order with the same `step`, but they
need not be next to each other: the `tool.result` and its `budget.tick` are
written when the agent reports the result, and whatever the agent did in
the meantime, a model request included, sits between. They carry the `step`
of their `tool.call` even when the run has moved on to a later one, so
`step` does not only rise through such a trace. Find a call's result by
`parent`, as everywhere. A call that was allowed and never reported on has
no `tool.result`. A denied one has all four events together.

A `model.request` made through the endpoint has an empty `tools`: the tools
offered were the agent's own, and their definitions are in `params.tools`
as the agent sent them.

For every model call: `model.request`, `policy.decision`, `model.response`.
A denied model call, or one the provider fails, has no `model.response`; the
next event is the `run.state` that halts the run.

When the decision is `ask`, four events sit between the `policy.decision` and
the result: `policy.ask`, a `run.state` of `suspended`, `policy.answer`, and a
`run.state` of `running`. An answer of no gives a `tool.result` with
`is_error: true`; for a model call it halts the run instead. `answered_by` is
`"cli"` for the terminal prompt, `"operator"` for an answer given to the
daemon with the run's answer token (from 0.6; before that the daemon wrote
whatever name the caller gave, `"sdk"` by default), and `"timeout"` when a
rule's `on_timeout = "deny"` turned an unanswered ask into a denial. From 0.7
it is `link:<device_id>` for an answer a paired device gave through
`tether-link`, which reaches the daemon with the operator credential; no
other caller can have that written. Such an answer also has `device`,
`signature` and `signature_alg`: the signature is the device's, checked by
the link before the answer was passed on, and recorded as it was given. Any
answer may have a `note`, and on a no the note is in what the agent is told:
the `tool.result` reads `denied by <answered_by>: <note>`, and a halted model
call's reason likewise. All four fields are absent when there is nothing to
say, so an answer without them is written as every earlier version wrote it.
An answer given with a resume, to the ask a run halted on, is recorded after
the resume marker on the ask the step raises when it is done again: its
`subject` is that new ask's, and the signature was made over the seq of the
abandoned one, the last `policy.ask` before the marker. An ask that
goes unanswered without that setting has no `policy.answer`: the `suspended`
state is followed by `halted` with the reason `ask unanswered after <n> s`.

Every `model.response` and every `tool.result` is followed by a `budget.tick`
with the same `parent`, holding the budget after that call.

Budgets are checked before a call's first event. A run that is out of budget
has no `model.request` or `tool.call` for the refused call: the next event is
a `run.state` of `halted` whose reason is `budget exceeded: <key> (<used> of
<limit>)`, where `<key>` is the `[budget]` key that was spent.

The kill switch is checked at the same point, and while a run is suspended
on an ask. Its halt reason is `kill switch: SIGINT` or `kill switch: halt
file <path>`.

A `checkpoint` is the last event of its step: it follows the step's final
`budget.tick` and the next event is the `model.request` that opens the next
step, or the `run.state` that halts the run, or from 0.8 the `tool.call` of
a [budget amend](#budget-amends) or of a [note](#steering-notes). The trace
up to and including
it is the checkpoint. The final step of a finished run has none.

`step` is 0 for the events before the first model request. Each
`model.request` opens the next step.

`tokens_used` counts input, output and cached tokens, read and written.
`usd_used` is the sum of the `price.usd` of every tick so far.

A message blob is `{"role", "content": [block, ...]}`. A block is `text`,
`tool_use`, `tool_result`, or `{"type": "provider", "provider", "block"}`,
where `block` is the provider's own JSON for a block Tether does not model,
kept unchanged.

## Budget amends

From 0.8 a limit of a run that is going can be changed from outside it, by
`tether budget amend` or the daemon's `AmendBudget`. Rule 2 holds for it as
for anything else: the amend is put to policy as a call, and the call is in
the trace whether it was allowed or not. In order, with the `step` the run
was on:

1. `tool.call` with `server` `tether`, `name` `budget.amend`, `arguments`
   `{"field", "to"}` and `external: false`. Its `id` is of Tether's making
   and starts `amend-`. A rule sees it as `tether.budget.amend`.
2. `policy.decision` about it.
3. `budget.amend`, only when the decision was `allow`.
4. `tool.result`: on an allow, a line saying what changed; on a deny,
   `is_error: true` and `denied by rule <name>: amend of <field> to <to> by
   <by>`, so a refused amend still says who asked.
5. `budget.tick`, whose limits are the new ones when there was an allow.

Events 2 to 5 have the `tool.call` as their `parent`.

This is not a tool call of the agent's. `tether` is not in the tool list of
`run.created`, no agent can call it, the call does not count toward
`max_tool_calls`, and it opens no step. To read what the agent did, leave
out every `tool.call` whose `server` is `tether` and the events whose
`parent` it is. `tether eval`, the viewer's counts and the phone's step
summaries all do.

Nobody is asked about an amend. A rule that says `ask` for one refuses it:
the `policy.decision` recorded is a `deny` whose `reason` starts
`ask_unsupported` and names the rule, there is no `policy.ask`, and the
result reads `denied by rule <name> (ask_unsupported): ...`. That is a limit
of 0.8 and not a promise.

An amend is applied at an event boundary of the run, the same places the
kill switch is checked: before a call's first event, ahead of the budget
check, so a limit raised in time is the one the call is held to; and while
the run is suspended on an ask, where the group sits between the `policy.ask`
and its `policy.answer`. Between two of the agent's calls it is written at
once. So the group is never inside another call's `tool.call` to
`tool.result` except across an ask's wait. One that is waiting when a step
ends is written before that step's `checkpoint`. One that arrives as the
checkpoint is being written comes after it, with the same `step`, and is
outside that checkpoint; a resume from the checkpoint applies it all the
same, as [Resumed runs](#resumed-runs) says.

The limit of a field at any event is the `to` of the last `budget.amend`
for it before that event, and the policy's when there is none. Every
`budget.tick` and every `policy.decision` carries the limits in force when
it was written, so a reader that knows nothing of amends still sees each
limit change, in the ticks. A limit lowered below what is already used
halts the run at its next call, the usual way: `budget exceeded: <key>
(<used> of <limit>)`.

`signature` is recorded as it was given, and the daemon does not check it.
The link does, before it passes an amend on: it is the device's signature
over `SignedBytes("amend", ...)` of `remote.proto` 0.3, whose `to` is a
whole number, millionths of a dollar for `max_usd`. The time and the nonce
that were signed with it are not in the trace, so the trace says which
device and does not by itself prove it.

A reader from before 0.8 carries `budget.amend` as an extension event and
reads the `tool.call` on the server `tether` as one more tool call. Its
replay of such a trace stops there, since it has no such tool.

## Steering notes

From 0.8 the person operating a run can post a note to its agent, with
`tether steer` or the daemon's `Steer`. A note is a channel and never an
injection: Tether puts it in no `model.request`. The agent asks for its
notes (`run.steer()` in the SDKs, `TakeSteers` on the daemon), is handed
the ones it has not had, and does with them what it likes. The trace holds
both halves: who said what, and what the agent was handed and when.

A run takes notes only if its agent said, when it created the run, that it
reads them: `run.created.data.steerable` is `true`, next to `model_only`
and absent like it when false. A note for any other run is refused before
policy is asked and leaves nothing in the trace: no `tool.call`, no
decision. That is every run whose agent only uses the model endpoint, and
every run being carried on after a resume, whose agent is gone.

A posting is put to policy as a call, like an amend, and is in the trace
whether it was allowed or not. In order, with the `step` the run was on:

1. `tool.call` with `server` `tether`, `name` `steer`, `arguments`
   `{"text"}` and `external: false`. Its `id` is the note's id. A rule sees
   it as `tether.steer`.
2. `policy.decision` about it.
3. `steer.note`, only when the decision was `allow`.
4. `tool.result`: on an allow, `note <id> posted by <by>`; on a deny,
   `is_error: true` and `denied by rule <name>: note by <by>`.

Events 2 to 4 have the `tool.call` as their `parent`. There is no
`budget.tick`: nothing was spent and no limit moved. The text is in the
`tool.call` so that a note policy refused is still in the trace; a refused
note has no `steer.note`. Everything [Budget amends](#budget-amends) says
of a call on the `tether` server holds here: it is not a tool call of the
agent's, it does not count toward `max_tool_calls`, it opens no step, a
rule that says `ask` refuses it with `ask_unsupported`, and it is written
at an event boundary of the run, in the same places.

A reading is one `steer.read`, written when the agent takes its notes,
with the `step` the run is on and no `parent`. It passes through no policy:
the posting did, and handing the agent what was posted to it is no side
effect. An agent that asks and has no notes leaves no event, so a loop may
ask on every turn. Each note is handed over once.

The notes waiting for an agent at any point are every `steer.note` whose
`id` no `steer.read` names, across the whole trace, including a stretch a
resume went back over. That is the definition: the run rebuilds its notes
from the trace this way on a resume, and anything that shows pending notes
counts them this way.

A note's id is made once, from the run's clock and a count, when the
posting is recorded. A replay takes the id from the recording and makes
none of its own.

`signature` is recorded as it was given, and the daemon does not check it.
The link does, before it passes a note on: it is the device's signature
over `SignedBytes("steer", ...)` of `remote.proto` 0.3, or over
`SignedBytes("fork", ...)` for the note a fork from a phone opens with.

A reader from before 0.8 carries `steer.note` and `steer.read` as
extension events and reads the `tool.call` on the server `tether` as one
more tool call.

## Runs through the model endpoint

An agent that makes its own model calls can be pointed at the daemon as its
provider. Such a run is written in the same events, and nothing about it is
in the envelope: what marks it is inside `data`.

- **`run.created.data.model_only`** is `true` when the agent ran its own
  tools and reported none of them. The trace then has `model.*`, `policy.*`,
  `budget.tick`, `checkpoint` and `run.*` events and no `tool.*` events.
  The field is absent from every other run, including one made through the
  endpoint whose agent does report its tools. A reader from before 0.6
  ignores it.
- **`run.created.data.tools`** lists the tools Tether offers, as always.
  The agent's own tools are not in it.
- **`model.request.data.tools`** is empty for a request made through the
  endpoint, and the agent's tool definitions are in `params.tools` as the
  agent sent them. Its system prompt is the first message, as for any
  request.
- **`tool.call.data.server`** is `agent`, with `external: true`, for a tool
  the agent ran itself and reported. "Ordering guarantees" above says how
  such a call's result may sit apart from it.

## Resumed runs

A resumed run appends to its own trace. The resume is marked by a `run.state`
of `running` with the reason `resumed`, whose `step` is the step of the
checkpoint the run went back to (0 if it had none). `seq` stays dense and the
hash chain continues across it.

Because resume goes back to a checkpoint, the events between that checkpoint
and the marker were abandoned: the start of a step, and the `run.state` that
halted it. They stay in the trace, and the step is then recorded again after
the marker with the same `step` number. To read the run as it finally went,
drop everything after the last checkpoint that precedes each marker, up to
but not including the marker. A trace can be resumed more than once.

A crashed run has no closing `run.state`, and may end in a partial line.
Resume drops a last line that has no newline before it appends.

A resume may hold the run to another policy than the one it had. The
marker then has a `policy` field: the new policy file whole, as
`run.created.data.policy` has the first. The run is held to it from the
marker on, so every `policy.decision` and every budget limit after the
marker is that policy's, and every one before it is the earlier policy's.
A resume under the same policy writes no `policy` field. The policy in
force at an event is therefore the `policy` of the last resume marker
before it that has one, and `run.created`'s if there is none. A `policy`
field on a `run.state` that is not a resume marker means nothing.

A reader from before 0.6 ignores the field. It reads such a trace without
error and takes the whole run to have been under its first policy.

A [budget amend](#budget-amends) outlives a resume under the same policy.
The resumed run reads the amends back from the trace: every `budget.amend`
since the policy in force came in, the latest for each field, whether or not
it is in the stretch the resume abandoned, since an amend was the operator's
doing and no part of the step that is done again. A resume that changes the
policy takes all four limits from the new file, and no amend from before its
marker applies after it.

[Notes](#steering-notes) nobody has read outlive a resume as well, under
any policy: a note that was allowed stays posted. The resumed run holds
every `steer.note` no `steer.read` names. Tether's own loop, which carries
a resumed run on, asks for none, so they stay unread unless something
drives the run through `tether-core` and takes them.

## Forks

A fork is a run that starts where another run was at the end of a step. It
has a run id and a trace of its own, numbered from `seq` 0 with its own hash
chain, and that trace holds only what the fork did. What came before is the
parent's, and the fork has it by reference, not by copy: its `run.created`
has a `parent` field.

```json
"parent": {
  "run_id": "run_1798264496655",
  "step": 1,
  "seq": 10,
  "hash": "blake3:f3dd4048ea53d4ab4d852cd782926214dd3952b2b514c73f982b87f0249c4d5c"
}
```

- `run_id`: the run it was forked from. That run's trace is looked for
  beside the fork's, as `<run_id>.jsonl`, so a trace that is forked is named
  for its run and its run id is a plain file name.
- `step`: the last step of the parent the fork keeps. The fork's first step
  of its own is `step + 1`.
- `seq`: the last event of the parent the fork keeps, which is the last
  event of that step as the run finally went, a `run.created`, `run.state`
  or `run.finished` aside. Everything in the parent after it is no part of
  the fork.
- `hash`: the `hash` of the parent's event at `seq`.

The field is additive and inside `data`; a fork adds no event type. A reader
from before 0.8 ignores it, and reads a fork as a run that begins at a step
other than 0 with no history.

**The whole run** is the parent's lines 0 to `seq`, read as any trace is
(abandoned stretches of a [resumed](#resumed-runs) parent included),
followed by the fork's own. Where a
reader needs one sequence, as replay, resume and diff do, it numbers the
joined events densely from 0 and shifts each `parent` and `subject` of the
fork's events by the number kept. Blobs are looked for in the fork's store
and then in each ancestor's. A parent may itself be a fork, and the
references are followed until a run that is none. A fork made at a step the
parent only keeps names the run that holds the event, not the parent.

**Verifying.** Because `hash` is inside the fork's first event, the fork's
own chain covers it. `tether verify` on a fork verifies the fork's chain,
then opens the parent, verifies its chain up to `seq`, and checks that the
hash there is the one the fork names, and so on up. It fails if a parent is
missing, is shorter than `seq`, or has another hash there. Bytes of the
parent after `seq` are not the fork's and are not checked.

**How a fork opens.** Its first four events all have the `step` of the
parent's it keeps:

| seq | type | |
| --- | --- | --- |
| 0 | `run.created` | as for any run, with `parent`; `policy` is the policy the fork is held to, whole, whether it was given or is the parent's |
| 1 | `run.state` | `running`, with the reason `forked` |
| 2 | `budget.tick` | what the parent had used by `seq`, against the fork's limits; its envelope `parent` is 0, the `run.created`, and it has no `price` |
| 3 | `checkpoint` | of that step, so a resume of the fork never goes back past its start |

The tick is where the fork's counters start: tokens, dollars, tool calls and
wall seconds go on from the parent's, so a fork is one run's worth of budget
and not a fresh one. Something that works out what each step cost takes the
difference from that tick, not from zero. Under a limit below what the
parent had used the fork halts before its first call, with a `run.state` of
`halted` straight after the checkpoint.

A fork made with no policy of its own is held to the parent's as it was in
force at `seq`: the policy of the last resume marker that has one, or
`run.created`'s, with every [budget amend](#budget-amends) made under it up
to `seq`. Those limits are in the opening tick; the amends themselves stay
in the parent. A fork given a policy takes all four limits from it, and no
amend of the parent's applies.

A reason given for the fork is recorded after the checkpoint as a
[steering note](#steering-notes), by the same four events as any note,
still in the kept step. Nothing takes it: a fork is carried on by Tether's
own loop, as a resumed run is, so its `run.created` has no `steerable`.

A fork that halts is resumed like any run, appending to its own trace. A run
with `model_only`, or one whose agent ran tools of its own, cannot be
forked, since nothing could carry it on.

## Reruns

From 0.9. A rerun is the agent's own program started again and answered from
a recording of an earlier run of it (`tether rerun`). It is a run like any
other, with a run id and a trace of its own, and that trace is complete: the
program's requests are recorded as it makes them, so every event of the run
is in it. Its `run.created` names the recording in the `parent` field a
[fork](#forks) uses, with one more key:

```json
"parent": {
  "run_id": "run_1798264496655_0",
  "step": 5,
  "seq": 61,
  "hash": "blake3:f3dd4048ea53d4ab4d852cd782926214dd3952b2b514c73f982b87f0249c4d5c",
  "mode": "rerun"
}
```

- `run_id`: the run that was recorded.
- `step`: the last step of the recording.
- `seq`: the last event of the recording, whatever it is.
- `hash`: the `hash` of the recording's event at `seq`, so the recording can
  be told from another trace of the same name.
- `mode`: `"rerun"`. A fork has no `mode`, and that is how the two are told
  apart: **a `parent` with no `mode` is carried by reference, and a `parent`
  with `mode: "rerun"` is not carried at all.** A reader that meets a `mode`
  it does not know reads the trace alone, as for a rerun.

So nothing here is read through the reference. `tether verify`, `diff`,
`pack`, `replay` and `resume` take a rerun's trace as it stands and never
open the recording, which need not be beside it, or exist. The reference
says where the run's answers came from and nothing more. The run id, the
`seq` numbering and the hash chain are the rerun's own, from 0. A build
before 0.9 does not know `mode` and reads such a `parent` as a fork's: it
looks for the recording beside the trace and joins the two.

**While the program asks what the recorded run asked,** each event is the
recorded one again. A `model.response` has the recorded message, usage and
`latency_ms`, its `budget.tick` the recorded `price`, a `tool.result` the
recorded content and `duration_ms`, and every event the recorded `ts`, as in
a `tether replay`. No provider was called and no tool ran. Policy is not
played back: it is evaluated again, on the recorded policy or the one the
rerun was given, so a `policy.decision` is this run's own. Where the decision is an ask, the recorded `policy.answer` is given again only to the call it was given for, the same tool and arguments or the same messages, and a recorded yes only where the recording also has that call's result or response. For any other ask whoever is there now is asked, so a yes in a recording never lets a different call, or one that will run for real, go ahead. What the operator
asked of the recorded run, a [budget amend](#budget-amends) or a
[note](#steering-notes), is made again by the run where the recording has
it, under the recorded id. A recorded [launch](#launched-runs) is not: the
program was started by whoever reran it, so the rerun has no
`launched_from` and none of the launch's three events.

The exception is a rerun whose program the daemon started from the same
`[[agent]]` table: `Fork` with `rerun`, which is `tether fork --rerun` with
no command. That program was launched again, so the run has a
`launched_from` of its own: the same `agent`, `by` whoever asked for the
fork, and `task_sha256` of the task given this time, which is the parent's
or the hash of nothing. The launch's three events are where the recording
has them, under the recorded id and time, with the decision made again by
the policy the run starts under, before the program is started. With
`device`, `signature` is the device's signature over
`SignedBytes("fork_rerun", ...)` of `remote.proto`, which covers the
parent, the step, the note and the task.

**Where the recording ends,** which is when every recorded response and
result has been given and the program asks for more, the run goes on live.
Events from there carry the time they were written and what the live model
and tools did. The first live tool call is made in a fresh workspace,
`<rerun>.workspace`, after the calls answered from the recording have been
run again in it; a call to an `external` tool is never made a second time.
Nothing in the trace marks the place. It is where the events stop being the
recording's, and `tether diff <recording> <rerun>` names it.

**Where the program diverges,** which is when it asks something the
recording has no answer to while recorded answers are still not given, the
request is recorded as any is, `model.request` or `tool.call` and then its
`policy.decision`, and the next event halts the run:

| type | data |
| --- | --- |
| `model.request` | the request that differs, in the step it starts |
| `policy.decision` | about it |
| `run.state` | `halted`, with the reason `diverged: model request 3 has no recorded response: message 4 of 5 differs from the recording` |

The reason starts with `diverged: ` and then says which request, counted
from 1 over the program's model requests, and which of its messages is the
first the recording does not have there. For a tool call it names the call:
`diverged: tool call exec {"argv":["ls"]} is not in the recording`. The
request has no `model.response` and the call no `tool.result`. With
`--live-after-divergence` there is no halt: the request is answered live
and the run goes on as it does past the end of a recording.

**A rerun that is a fork** (`tether fork --rerun`) is answered from the
recording only to the end of a step, and forked there. Its `parent` has the
same five keys, with `step` the step it was forked at, `seq` the last event
of that step in the recording and `hash` the recording's hash there. Where
a [fork](#forks) by reference opens with its marker, this one has it in the
middle of its own trace, at the first of the program's calls after the
recording has given all it has up to that step:

| type | data |
| --- | --- |
| `run.state` | `running`, with the reason `forked`; and `policy`, the full text of the policy file, if the fork was given one |
| `budget.tick` | what has been used so far, against the limits now in force; its envelope `parent` is the marker, and it has no `price` |
| `tool.call`, `policy.decision`, `steer.note`, `tool.result` | the fork's note, if it has one, as for any [steering note](#steering-notes), by `operator` |

All of them are in the step the fork keeps up to, and they carry the time
they were written. Before the marker the run is held to the recording's own
policy, so the kept steps come out as they were recorded; from the marker
on it is held to the marker's `policy` if it has one, with all four limits
from it and none of the amends made before, and otherwise to the same
policy with its amends. The counters are not reset either way: what the
kept steps used counts against the fork, so under a limit below that the
run halts before its first live request. The policy in force at an event is
the last one brought in at or before it, by `run.created`, a resume marker
or a fork marker. The note is there for the program's next reading of its
notes, a `steer.read`, which a program that asks before each request makes
before the first live `model.request`. A step that ends in a call the recording's policy refused is
forked after that call, which is refused again. A divergence before the end of the
step halts the run as above, whatever was asked for, and such a trace has
no marker: it was never forked.

A replay or a rerun of such a trace finds the marker in its recording and
writes it again in the same place, taking up its policy there.

A rerun is for a run whose tools Tether ran. A recording with `model_only`,
or with a `tool.call` under the server `agent`, is refused before any trace
is made, and so are a fork and a run that was [resumed](#resumed-runs).

## Launched runs

A run can be started by a launch: `tether launch <name>`, or a paired
phone, naming an `[[agent]]` table of a policy file. The daemon makes the
run and only then starts the table's program. No event type is added.
`run.created.data.launched_from` says what the run was launched from:

| Field | Meaning |
| --- | --- |
| `agent` | The `name` of the `[[agent]]` table |
| `task_sha256` | SHA-256 of the UTF-8 bytes of the task the program was given, in lowercase hex. Of nothing, when no task was given |
| `by` | Who launched it: `operator`, or `link:<device>` |
| `device` | Only on a launch from a paired device: the device's id |
| `signature` | Only with `device`: the device's signature over the launch, in lowercase hex |
| `signature_alg` | Only with `device`: `ecdsa_p256_sha256` or `ed25519` |

**The task is not in the trace.** It is given to the program in its
environment, as `TETHER_TASK`, and Tether writes it nowhere: not in
`run.created`, not on the call below, not in a result. The hash is there so
that someone who has the task can show it is the one this run was given.
What the program then does with its task is the program's to record, by
its own calls: a task it sends to the model is in that `model.request`.

The launch is put to the run's policy as a call, like an [amend](#budget-amends),
before the program is started. It is the run's first three events after
`run.created` and the `run.state` that follows it, all at step 0:

1. `tool.call` with `server: "tether"`, `name: "launch"` and
   `arguments: {"name": <agent>}`. The `id` is `launch-<ms>`.
2. `policy.decision`, as for any call: `allow` or `deny`, the rule's name,
   and `subject` the `seq` of the `tool.call`.
3. `tool.result`: on an allow, `<agent> launched by <by>`; on a deny,
   `is_error: true` and `denied by rule <name>: launch by <by>`.

Events 2 and 3 have the `tool.call` as their `parent`. There is no
`budget.tick`: nothing was spent. As with every call on `tether`, it is not
one of the agent's, counts toward no limit and opens no step.

On an allow the program is started and the trace goes on as the run does.
On a deny nothing is started and the run ends there:

| `seq` | Event | |
| --- | --- | --- |
| 0 | `run.created` | with `launched_from` |
| 1 | `run.state` | `running`, reason `start` |
| 2 to 4 | `tool.call`, `policy.decision`, `tool.result` | the launch, refused |
| 5 | `run.state` | `finished`, reason `launch refused: <the decision's reason>` |
| 6 | `run.finished` | `outcome` is `{"launched": false}` |

A refused launch is `finished` and not `halted`: there is nothing to resume.
A rule that says `ask` refuses a launch, with a `reason` that starts
`ask_unsupported`, as it does an amend.

A launched run that ran is finished by its program through an SDK, or by
the daemon when the program exits, with the outcome `{"exit_code": n}`
(`null` for a program a signal ended). If the table's `command` could not
be started at all, the run is finished with the outcome `{"error": ...}`.

`signature` is recorded as it was given, and the daemon does not check it.
The link does, before it passes a launch on: it is the device's signature
over `SignedBytes("launch", ...)` of `remote.proto`, which covers the
project, the table's name and the task.

A replay makes the launch call again at the same place, by the run itself,
and puts it to policy again; it starts no program. A reader from before 0.8
reads past `launched_from` and reads the `tool.call` on the server `tether`
as one more tool call.

## Size limits

One serialized event is at most 1 MB. Anything larger must have spilled to a
blob; a writer that would exceed the cap fails the run with
`EventTooLarge` rather than writing a bad line.

A reader holds to the same cap. It reads a line only as far as an event may
be long, and reports a longer one as malformed without reading it to its
end, so a file that is one endless line costs a reader no more memory than
one event. Reading stops there, checked or not: what follows such a line
cannot be told apart from it.

A blob has no size cap. A reader that only checks one, as `verify` does,
hashes it as it reads and does not hold it.

## Compatibility

Schema v0 is frozen as of 2026-11-21. A trace written by v0.3.0 or any later
release is read by every release after it: `inspect`, `verify`, `diff`,
`replay`, `resume` and `unpack` keep working on it, and its hash chain keeps
verifying, since the chain is over the bytes of each line as written.

What can still change without a new version:

- **A new optional field** in an event's `data`. Readers ignore fields they
  do not know, and a field that is absent reads as its default.
- **A new event type.** A reader that does not know a type carries it as an
  extension event and leaves it out of replay and diff, as it does `ext.*`.
- **The four types no release has written yet:** `run.child`,
  `sandbox.exec`, `sandbox.exit` and `nondeterminism`. Their `data` is not
  frozen until a release writes them.

What needs `v` to go up: removing or renaming a field or a type, changing
what a field means or the type of its value, changing the envelope or its
field order, changing how the hash chain is computed, or changing where blobs
live. When `v` goes up, the reader for `v: 0` stays in `tether-trace`, so
old traces are still read. A build refuses a trace whose `v` is newer than it
knows, by name, and does not guess.

The freeze is held by a test, `crates/tether-trace/tests/compat.rs`. It reads
traces and a pack written by the v0.3.0 release, kept in
`crates/tether-trace/tests/fixtures/`, and checks that they verify with the
same hashes, that each event written back out is the line it was read from,
and that diff and resume still read them the same way. The fixtures are never
regenerated: if the test fails, the change is a breaking one.
