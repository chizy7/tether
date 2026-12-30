# Replaying an agent run exactly, and what it takes

[Tether](https://github.com/chizy7/tether) is a Rust harness that wraps an
agent somebody else wrote. Every model call and tool call the agent makes
goes through it, is checked against a policy, and is written to a trace. This
is about one property of that trace: you can run the agent again from it,
with no network and no cost, and get the same run. Not a similar run. The
same events, equal field for field.

That sounds like a logging feature. It turned out to be the design decision
everything else hangs from, and getting it exactly right took more care than
expected. This write-up covers why it is worth having, the four decisions
that make it work, and where it stops working.

## What you get

Here is a recorded run of a small agent that writes a note, tries to delete
its workspace and is refused. Replaying it and comparing the two:

```
$ tether replay run.jsonl --out replay.jsonl
every request was answered from the recording

$ tether diff run.jsonl replay.jsonl
step  requests  tool calls  decisions  (a/b)
   1       1/1         1/1        2/2  same
   2       1/1         1/1        2/2  same
   3       1/1         1/1        2/2  same
   4       1/1         0/0        1/1  same

no divergence
```

On its own that is a party trick. It becomes useful when you change one
thing and replay again, because whatever differs is then caused by the thing
you changed.

**Change the policy.** Policy is the one part of a run that is not played
back. It is evaluated again, so you can hold an old run to new rules and see
what they would have decided, without the agent doing anything:

```
$ tether replay run.jsonl --policy strict.toml --out strict.jsonl
$ tether diff run.jsonl strict.jsonl
the two runs were held to different policies

first divergence: step 1, policy.decision: the outcome differs
  a (seq 7): allow (rule write-workspace)
  b (seq 7): deny (rule write-workspace: denied by rule write-workspace)
```

A week of production traces is a test suite for a policy change, and running
it costs nothing.

**Change the prompt or the model.** Now the recording cannot answer, because
the model was never asked this question. The replay follows the recording up
to the first request that differs, then goes live: real model, real tools, a
fresh workspace. Everything before that point is free and identical, and
`diff` shows the exact request where the two runs part.

**Do that over a suite.** `tether eval` is this, twenty times, plus
assertions over each new trace: did it finish, did it stay under a cost, was
anything refused, did it write the file. In the example in the repo, twenty
tasks recorded against a real model all pass against their own recordings.
Asked again under a
prompt that tells the agent to tidy up after itself, one fails, because the
agent tried `rm` and the policy refused it. The table names the rule.

There is no eval engine in Tether. Eval is replay, diff and a table. Resume
after a crash is replay up to the last checkpoint, then live. The trace
viewer and the OpenTelemetry export read the same file. None of them needed
new state, and that is the first decision.

## Decision 1: the trace is the only state

A run in Tether is one append-only file, one JSON event per line. The rule
is that no part of the system holds anything that is not also an event in
that file. Budgets spent, the state of the run, a question waiting for a
human: if it matters, it is in the trace.

The rule is easy to state and annoying to keep. A cache of the message
history in memory is state. A counter of dollars spent is state. Each one is
fine as long as it can be rebuilt from the file, and a bug the moment it
cannot.

What the rule buys is that every feature after it is a reader:

- **Resume** reads the trace to the last checkpoint and carries on, appending
  to the same file. There is no separate checkpoint format. A checkpoint is
  an event that says "the trace up to here is a consistent place to start
  from".
- **Replay** reads the trace and answers the agent from it.
- **Diff** reads two.
- **Eval** reads the output of replay.

It also means a run is one thing you can hand to someone. `tether pack` puts
the file and its payloads in a tar, and every command reads the tar in place.

Each event carries the BLAKE3 hash of the one before it, computed by the
single task that writes the file. That catches truncation and edits in
place, which is what goes wrong by accident. It is not a signature: someone
who can rewrite the whole file can rewrite the chain.

## Decision 2: capture nondeterminism at the boundary

For a replay to be exact, everything the run learned from outside has to be
in the trace, recorded on the way in. There are six sources:

| Source | Recorded as | Under replay |
| --- | --- | --- |
| The model | `model.response`, with its price, or the provider's error | Given back, matched on the hashes of the request's messages |
| Tools | `tool.result` | Given back, matched on tool name and arguments. The tool does not run |
| A human answering an ask | `policy.answer` | Given back, in order |
| The operator changing a budget | The `tool.call` on the server `tether`, and its `budget.amend` | Made again at the same place by the run itself, and put to policy again |
| The operator launching the run | `run.created.data.launched_from`, and the `tool.call` on the server `tether` named `launch` | The call is made again at the same place by the run itself and put to policy again. No program is started, and the task is in neither the recording nor the replay |
| The operator posting a note | The `tool.call` on the server `tether` and its `steer.note`; what the agent was handed, as `steer.read` | The posting is made again at the same place by the run itself, with the recorded id, and put to policy again. The reading is the agent's, so whoever replays asks for the notes where a `steer.read` is recorded |
| The clock | Timestamps and durations on the events | Restored (see decision 4) |

The agent does not know which it is talking to. In a replay it makes the
same two calls it always makes, and what answers is a stand-in built from the
recording instead of a provider and a sandbox.

Two details mattered more than they looked.

**Requests are matched by content, not by position.** A replayed model
request is looked up by the hashes of its messages. If the agent sends
exactly what it sent before, it gets exactly what it got before. If it sends
anything else, there is no entry, and that is the definition of divergence.
Matching "the third request" by position would happily hand a recorded
answer to a different question.

**A refused call has no result to replay.** If the recording denied a tool
call, the tool never ran, so there is nothing recorded for it. Replay under
a looser policy that now allows the call therefore diverges at that point:
it needs something the recording does not have. Replay under a stricter
policy does not diverge at all, because refusing a call needs nothing from
outside. That asymmetry is why the policy example above runs to the end.

**A budget amend is replayed by the run, not by whoever replays it.** An
amend came from outside the agent, so the agent's stand-in has no call to
make for it. The run loop finds the recorded amend at the boundary it was
applied at and applies it again there, with who made it. It goes through
policy like the first time, so `replay --policy` with a rule that refuses
amends drops it, the old limit stands, and the replay halts where the
recording carried on. `tether diff --decisions` then names
`tether.budget.amend` as the decision that changed.

**A note is replayed in two halves, because it has two.** The posting came
from outside the agent, like an amend, and the run loop brings it back the
same way, under the id the recording gave it. The reading was the agent's
own call, so the agent, or `tether replay` standing in for it, makes it
again: once for each `steer.read` in the recording, at that place. An
asking that found no notes wrote no event, so a loop that asks on every
turn replays without a divergence, and a stand-in that asks only where the
recording has a reading hands over the same notes at the same request.
Under `replay --policy` with a rule that refuses `tether.steer`, the
postings are recorded as refused, the readings come back empty and write
nothing, and `tether diff --decisions` names `tether.steer`.

## Decision 3: one blob per message

An agent's model request contains the whole conversation so far. Step 1
sends one message, step 2 sends three, step 40 sends about eighty. Written out
naively, a trace stores the first message forty times, and a long run's
trace grows with the square of its length.

So a `model.request` event does not contain messages. It contains a list of
hashes:

```
step 1  "messages": ["blake3:4d51…"]
step 2  "messages": ["blake3:4d51…", "blake3:258e…", "blake3:68fa…"]
```

Each message is stored once, in a directory beside the trace, under the
BLAKE3 hash of its content. A step adds the new messages and nothing else.
The history is never copied.

This was done for size. It paid off somewhere else. The list of hashes is
exactly the key replay needs: two requests carry the same conversation if and
only if their lists are equal, and comparing them is comparing a few short
strings. Diff uses the same lists. When two runs part, the first hash that
differs names the message that changed, and `diff` prints both versions from
the two blob stores. Storing per message is why the tool can say "message 1
of 2 differs" and not just "the request differs".

Large tool results get the same treatment: anything over 32 KB goes to the
blob store and the event keeps the hash.

## Decision 4: restore timings, do not measure them

This is the one with two tempting wrong answers.

A trace is full of times. Every event has a timestamp. A model response has
a latency, a tool result a duration, and the budget events carry how many
seconds of wall clock the run has used. All of them come from reading the
clock, and a replay that reads the clock gets different numbers every time.

The easy fix is to tell `diff` to ignore those fields. That hides the
symptom and leaves a real bug. A run can halt because it ran out of its
wall-clock budget. Replay it with live timing and it finishes in forty
milliseconds, never reaches the limit, and carries on past the point where
the original stopped. The replay is now a different run.

The second idea is a replay clock that hands back the recorded readings in
order. That works until someone changes the run loop to read the clock one
more time, or one fewer. Then every reading after it is off by one, silently.
It ties the correctness of every old trace to the exact sequence of clock
reads in the code that wrote it.

What Tether does: as the replay writes each event, it finds that event's
counterpart in the recording, the next recorded event of the same kind
within the same call, and copies its timestamp and timing fields. The budget
check before each call uses the recorded elapsed time, so a run that halted
on wall clock halts at the same place. Nothing depends on how many times the
loop looks at the clock.

The result is stronger than "diff finds nothing". A replay's events are
equal to the recording's in every field except the run id and the hash
chain.

After a divergence the clock is live again. Elapsed time carries on from the
recorded figure, and timestamps jump from the recording's to now.

## Where determinism breaks

A replay is exact for as long as the agent asks the same questions. Here is
what ends that, and what happens when it does.

**The agent itself is nondeterministic.** If the agent shuffles a list or
puts the current date in a prompt, its second run sends a different request
and the replay diverges there. Tether cannot fix this and does not try. It
reports it, which is often useful: a replay that diverges with nothing
changed has found nondeterminism in the agent. There is a second way to
replay that avoids the question, which is that `tether replay` does not run
the agent at all. It re-issues the recorded requests and tool calls in
order, so the recording plays back whatever the agent's code does today.

**You changed something on purpose.** This is the useful case. The replay
stops at the first request it cannot answer and exits 1, or with
`--live-after-divergence` it carries on against the real model:

```
$ tether replay run.jsonl --system "Be brief."
left the recording and stopped: model request has no recorded response:
message 1 of 2 differs from the recording
```

**Going live needs the workspace to be where the recording left it.** Up to
the divergence no tool has actually run, so the sandbox is empty. Before the
first live tool call, Tether runs again the calls that had been replayed, in
a fresh workspace, never the original's. That rebuilds the files.

**Some tools must never run twice.** Rebuilding a workspace by running
`write_file` again is harmless. Sending an email again is not. A tool marked
`external` always gives back its recorded result and is never invoked again,
before or after a divergence.

**Request headers are not in the trace.** The trace records the request
body. Going live with a recorded request that depends on a header needs the
header added back, and today that is done by name for the one case that has
come up.

## Runs Tether only watched

Everything above assumes Tether sits at both of the agent's call sites: it
makes the model call and it runs the tool. Many agents cannot be wrapped
that way. A framework such as the Claude Agent SDK, or a program such as Pi,
has its own loop and makes its own model calls. For those Tether stands
where the model provider stands: the agent is given Tether's address as its
base URL, and each request is recorded on its way to the real provider
(`tether run --endpoint`).

What Tether sees of such a run is less, and what a replay of it can do is
less by the same amount. There are two cases.

**Model-only.** The agent runs its own tools in its own process and tells
Tether nothing about them. The trace holds every model request and response
and no tool calls, and says so in its first event (`model_only: true`).

**With a tool hook.** The agent calls out before and after each tool. Before,
it asks, and Tether puts the call to the policy and records the decision.
After, it reports the result, and Tether records that. The trace then has
the tool calls too, under the server `agent`. Tether still did not run them.

What a replay of either can do:

- **Play the run back exactly.** `tether replay` re-issues the recorded
  model requests in order and answers each from the recording. For a run
  with a tool hook it also asks about each tool as the agent asked, and
  reports each result as the agent reported it, at the place in the run
  where the agent did. The new trace is equal to the old one event for
  event. No key, no network and no agent are needed.
- **Hold the run to another policy.** For a run with a tool hook, the
  agent's tool calls are in the trace with their arguments, so `tether
  replay --policy`, `tether policy test` and `tether diff --decisions` all
  work on them. A call the new policy refuses is recorded as refused, and
  the result the agent had reported for it is left out, since the agent
  would not have run it.
- **Compare two runs of the agent.** Two recordings of the same agent line
  up by step, and `diff` names the first message that differs, as for any
  two traces.

What it cannot do:

- **Decide anything about tools it never saw.** A model-only trace has no
  tool calls, so a policy has nothing in it to decide, and `policy test`
  says there are none where it would otherwise say nothing changed. An eval
  assertion about a tool or a file has nothing to read either. What the
  agent did with its tools is visible only in the conversation: the tool
  results it sent back to the model are in the next request's messages.
- **Carry on live.** After a divergence, `--live-after-divergence` goes on
  as a plain loop over the model and Tether's own sandbox tools. It has
  neither the agent's loop nor the agent's tools, so a call to one of them
  is refused as a tool nothing listed. Changing the prompt or the model of
  such a recording shows where the run would part, and no further. The same
  goes for `tether resume`.
- **Run the agent again against the recording.** `tether rerun` and
  `tether fork --rerun` do that for a run whose tools Tether ran (see
  [Re-running the agent](#re-running-the-agent)). They refuse these runs:
  the agent would run its own tools again for real while its model calls
  were answered from the recording. An agent like this also rarely sends
  the same request twice: its prompts tend to carry the date and the
  working directory.
- **Vouch for what a tool did.** A recorded result is what the agent's hook
  said the result was. Tether ran nothing and checked nothing. And a
  refusal is carried out by the hook: the trace shows that Tether said no,
  not that the tool did not run.
- **Reproduce the request byte for byte.** The trace keeps each request in
  Tether's own form: the messages as blobs, the rest of the body as
  `params`. That is the same request, not the same bytes, and the request
  headers, which carry an agent's beta flags, are not kept at all. The
  response is kept whole, as the provider sent it.

One thing differs in the shape of these traces. Tether holds nothing while
the agent runs a tool, so an agent that runs tools side by side, or starts
its next request before a slow tool is done, leaves a `tool.result` that
comes after later events. It still belongs to the step of its call, and
replay puts it back in the same place.

## Fork

Replay asks what the same run does under a change. A fork asks what the run
would have done from one point on, and lets it really do it.

```
$ tether fork .tether/run_1798264496655.jsonl --at 1 --policy allow-rm.toml \
    --note "what if the rm had been allowed"
forked run_1798264496655 after step 1 as run_1798264513284
trace: .tether/run_1798264513284.jsonl
workspace: .tether/run_1798264513284.workspace
note steer-1798264513293-1 recorded
finished: Cleared out.
```

`--at 1` keeps the parent's first step and goes live at the second. The fork
is a new run with a trace of its own beside the parent's, and the parent is
only read. It is `--live-after-divergence` with the divergence put where you
choose: the steps it keeps are not run again against the model, the
workspace is rebuilt in a fresh directory by running again the tool calls
those steps made, and a call to an `external` tool gets its recorded result
back. From there the real model answers and real tools run.

**It keeps the parent by reference.** The fork's trace holds only what the
fork did. Its first event names the parent, the last event it keeps and the
parent's hash there, so the trace is still the only state (decision 1): the
run is the parent up to that event and then the fork, and `tether verify`
on the fork checks both. Change one byte of the kept part of the parent and
the fork no longer verifies. `tether pack` puts the kept part in the tar, so
a fork that leaves its directory still stands alone.

```
$ tether verify .tether/run_1798264513284.jsonl
ok: 32 events and 11 kept of the runs it was forked from, 10 blobs (1389 bytes), head blake3:46c4a1d7...
```

**It goes on from the parent's budget.** The fork starts with what the
parent had used by the end of the step: tokens, dollars, tool calls and
seconds. With no `--policy` it is held to the parent's policy as it stood
there, amends included. With one, the limits are that file's, and a limit
below what was already used halts the fork before its first call. That is a
cheap way to ask what a tighter budget would have stopped.

**Diff reads the pair as two whole runs.** The kept steps are the same
events, so they compare as equal and the first difference is the fork's.

```
$ tether diff --decisions .tether/run_1798264496655.jsonl .tether/run_1798264513284.jsonl
a: run_1798264496655 (35 events)
b: run_1798264513284 (32 events, forked from run_1798264496655 after step 1)
the two runs were held to different policies

1 decision differs, 6 the same, 1 in one run only

step 2  exec {"argv":["rm","-rf","."]}
  a (seq 16): deny, rule no-rm: deleting files is off limits in this run
  b (seq 13): allow, rule anything
```

What a fork is not:

- **It is not the agent, unless you say `--rerun`.** The live half of a
  plain fork is the loop that carries a resumed run on: the model, the
  recorded tool list, and nothing of the agent's own program. An agent
  that does more between calls than pass results back will not be seen
  doing it, and a `--note` is recorded as the reason for the fork but is
  read to no model. `tether fork --rerun -- <command>` makes the fork out
  of the agent's program instead: see
  [Re-running the agent](#re-running-the-agent). Either way a run whose
  agent ran its own tools cannot be forked at all.
- **It is not exact.** Everything after the fork point is live. Fork the
  same run twice at the same step and the two forks can differ.
- **It forks at the end of a step, not inside one.** To change what happens
  in step 3, fork at 2. A step the run is still in cannot be forked at.
- **A plain fork cannot be replayed yet.** `tether replay` refuses its
  trace, which is half a run. `inspect`, `verify`, `diff`, `pack`, `resume`
  and a fork of the fork all work. The viewer shows a fork's own events,
  not the ones it keeps. A `--rerun` fork's trace is the whole run and
  replays like any other.

The `parent` field and the events a fork opens with are in
[TRACE_FORMAT.md](TRACE_FORMAT.md) under "Forks".

## Re-running the agent

Replay plays a trace back without the agent: it reads the requests out of
the trace and makes them again. That answers "what does this run do under a
change to the model, the prompt or the policy" and says nothing about a
change to the agent's own code, which was never started. A rerun starts it.

```
$ tether rerun .tether/run_1798431317790_0.jsonl -- python agent.py
reran .tether/run_1798431317790_0.jsonl to .tether/run_1798431330125_1.jsonl
every request was answered from the recording, at no cost
compare with: tether diff .tether/run_1798431317790_0.jsonl .tether/run_1798431330125_1.jsonl
```

The program is started as `tether run -- <command>` starts it, and its run
is one the daemon answers from the recording. The pieces are the ones a
replay is made of: the model that answers from recorded responses by the
hashes of the request's messages, the tools that give recorded results by
name and arguments, the recorded timings and prices. What is new is who
asks. A replay's requests come out of the trace, so they match by
construction. A program's requests are whatever today's code sends, and
three things can happen.

- **It asks what it asked before.** Each answer is the recorded one. No
  provider is called, no tool runs, and no key is needed. The new trace is
  the old one again, event for event, apart from `run.created`.
- **The recording ends.** The program has been given every recorded
  response and result and asks for more, as it does when the recorded run
  was halted or cut short. From there the run is live, in a fresh workspace
  brought to where the recording left its own. That is not a divergence.
- **It diverges.** It asks something the recording has no answer to while
  recorded answers are still not given. The request is recorded and the run
  halts on it, and `tether rerun` exits 2:

```
left the recording and stopped: model request 3 has no recorded response: message 7 of 7 differs from the recording
```

  `--live-after-divergence` carries on live from there instead, which is
  how you see what the changed agent does next.

Policy is evaluated again, not played back, as in a replay. A recorded
answer to an ask is given again only to the call it was given for, and a
recorded yes only to a call the recording also answers. Anything else that
asks, asks whoever is there now: a yes in a recording never lets a
different call run.

**A fork with the agent in it.** `tether fork <run> --at N --rerun --
<command>` is a rerun to the end of step N and live from there. Steps 1 to
N cost nothing; at the end of step N the run is forked in its own trace (a
`run.state` of `running`, reason `forked`), a `--policy` comes into force,
a `--note` is recorded, and the program's next `run.steer()` has it. The
budgets go on from what the kept steps used. A program that diverges before
the end of step N has not reached the fork point: it is halted there and
the command exits 2, never carried on live from somewhere earlier. Because
the program made every request itself, the fork's trace is the whole run:
it verifies alone and replays.

For a run that was [launched](steering.md#a-launch) the command can be
left out. The run says which `[[agent]]` table it was launched from, and
the daemon starts that table's program again itself, with the task given
again as `--task` and checked against the hash the trace has. That fork
records a launch of its own. A run that was not launched, or whose table
is gone from the file, is refused and says which.

**A suite of them.** `tether eval <suite> --rerun -- <command>` starts the
program once for each recording in a suite and reads the suite's assertions
from each new trace. Its table says how far each recording answered the
program and where the program left it:

```
task       result    steps       usd  matched through  diverged at
colors     pass          2    0.0000                2  -
copy       diverged      1    0.0000                0  step 1: model request 1 has no recorded response: message 2 of 2 differs from the recording
```

A task that left its recording was stopped there and is neither passed nor
failed; `--live-after-divergence` runs it on and it is judged. That is a
regression test for the agent's code that needs no key.

What a rerun needs, and where it stops:

- **The program must ask the same questions in the same order.** That is
  the cost of matching by content. The date in a prompt, a list in a
  different order, a directory listing read by the program itself: each
  makes a request the recording has no answer to. Reading such things
  through a tool fixes it, since a tool's result is recorded.
  [Making an agent rerunnable](wrapping-your-agent.md#making-an-agent-rerunnable)
  has the usual causes and the fix for each.
- **Only runs whose tools Tether ran.** A `model_only` run and a run through
  the endpoint are refused before anything starts, for the reason above.
  So are a plain fork and a resumed run: what carried those on was Tether's
  loop, not the program.
- **Matched is not the same as correct.** A rerun that matches all the way
  says the program still asks what it asked. It does not say the answers
  are still right today; nothing live was asked.
- **Past the recording it is live,** and so not repeatable. Two reruns of
  the same recording agree exactly up to where they leave it.

The `parent` a rerun's `run.created` carries, and the events at a
divergence and at a fork point, are in [TRACE_FORMAT.md](TRACE_FORMAT.md)
under "Reruns".

## What it does not do

- **It replays the run, not the world.** A tool result is given back as it
  was recorded. If a command read a file that has since changed, the replay
  sees the old content. That is the point, and it is also why a replay tells
  you nothing about whether the run would work today. Going live does.
- **A trace holds what the agent saw.** Prompts, responses and tool output
  are stored in full and unencrypted. If a tool read a secret, it is in
  there.
- **Diff lines events up by position within a step.** One extra tool call
  shifts everything after it in that step. The first divergence is the one
  to read; after it the runs are doing different things.
- **Assertions see the trace, nothing else.** An eval can check what
  `write_file` wrote, because the content is in the event. It cannot check a
  file made by a shell command, because only the command and its output are
  recorded.
- **A model changing under the same name is invisible to replay,** which is
  exact by construction. It shows up the moment you go live, and comparing
  the two runs is how you find out.

## What it cost

A whole-trace read runs at about 200,000 events a second, so `inspect`,
`verify` and `diff` on a 100,000-event trace each take about half a second.
There is no index; one was planned, measured and found unnecessary.

The larger cost is discipline. Every new feature has to answer "where is
this in the trace?" before it is written, and every clock read and random
number in the core goes through a trait so it can be substituted. In return,
replay, resume, diff, eval, the viewer and the export are small programs
that read a file.

## Try it

No API key is needed; the examples come with a scripted model.

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/chizy7/tether/releases/latest/download/tether-cli-installer.sh | sh
git clone https://github.com/chizy7/tether
cd tether/examples/refuses
tether run --script script.json --policy tether.toml
tether replay .tether/run_*.jsonl --out .tether/replay.jsonl
tether diff .tether/run_*.jsonl .tether/replay.jsonl
```

The trace format is specified in [TRACE_FORMAT.md](TRACE_FORMAT.md) and is
frozen at v0. The mechanics above are in
[ARCHITECTURE.md](ARCHITECTURE.md) under "Checkpoint, resume, replay".

One honest note to end on: the default sandbox runs commands as ordinary
child processes and is not a security boundary. The
[README](https://github.com/chizy7/tether/blob/master/README.md#honest-note-on-sandboxing) says exactly what it does
and does not stop.
