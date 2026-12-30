# Steering a run

Watching a run and answering its asks is not always enough. Sometimes the
run is going the wrong way and one sentence would fix it. Sometimes it is
about to hit a budget you would rather raise than lose the work. Sometimes
you want to know what it would have done from step 3 on under other rules.
From 0.8 there are three things you can do to a run beyond answering it and
halting it, and one way to start one:

| | Command | What it is |
| --- | --- | --- |
| [A note](#a-note) | `tether steer <run> "text"` | A sentence for the run's agent, which it reads when it asks |
| [An amend](#a-budget-amend) | `tether budget amend <run> --max-usd 40` | A new value for one budget limit of a run that is going |
| [A fork](#a-fork) | `tether fork <run>.jsonl --at 3` | A new run from the end of a step of another |
| [A launch](#a-launch) | `tether launch <name> --task "text"` | A new run of a program your policy file names |

All four are done by the person operating the run, never by the agent. Each
goes through the run's policy as a call on a server named `tether`, and each
is in the trace whether it was allowed or refused, with who did it.

![Two panes. Above, a scripted agent works through six steps. Below, tether steer posts a note that the agent reads at its second step, tether budget amend raises max_usd from 0.35 to 1 before the fourth step would have halted the run, tether inspect shows the steer.note, steer.read and budget.amend events with their policy decisions, and then tether fork starts the run again from step 3 under half the budget, where it halts, and tether diff shows where the two part](media/steers.gif)

The recording is the
[steers example](https://github.com/chizy7/tether/tree/master/examples/steers),
with a scripted model and no API key. Everything in it is typed at a
terminal. A paired phone can do the same things through `tether-link`,
signed by the device; the phone app is not released and the recording does
not show one. See [From a phone](#from-a-phone).

## A note

```sh
tether steer run_1798410692628_0 "Say what each change is for." --dir .tether
```

A note is a channel and never an injection. Tether holds it until the
agent asks for its notes, hands it over once, and puts it in no model
request. What the agent does with it is the agent's decision: the examples
pass it to the model as a user message, and yours might stop, or change a
setting, or ignore it.

That means the agent has to be one that asks. A run takes notes only if its
agent created it `steerable` and calls `run.steer()` in its loop; see
[Reading notes](wrapping-your-agent.md#reading-notes). A note for any other
run is refused before policy is asked and leaves nothing in the trace, so
nobody writes to an agent that is not reading:

- a program that only uses the model endpoint (`tether run --endpoint`),
  which has no way to ask;
- a run carried on by `tether resume`, and every fork, which are Tether's
  own plain loop and not your agent.

A note is at most 4096 bytes. It is recorded in two halves, so the trace
says both who said what and what the agent was handed and when:

```
10  step 1  tool.call        tether.steer {"text":"Say what each change is for."}
11  step 1  policy.decision  allow (seq 10, no rule)
12  step 1  steer.note       steer-1798410701425-1 by operator: "Say what each change is for."
13  step 1  tool.result      ok, 0 ms, "note steer-1798410701425-1 posted by operator"
14  step 1  steer.read       the agent took steer-1798410701425-1
```

A note the agent never asked for again stays a `steer.note` with no
`steer.read`. `tether steer` exits 0 if the note was posted, 1 if policy
refused it and 2 if it could not be posted at all.

## A budget amend

```sh
tether budget amend run_1798410692628_0 --max-usd 1 --note "nearly there" --dir .tether
```

An amend changes one limit of a run that is going: `--max-usd`,
`--max-tokens`, `--max-wall-secs` or `--max-tool-calls`. It takes hold at
the run's next event, so raising a limit before the run reaches it keeps
the run going. Lowering one below what is already used halts the run at its
next call, which is a way to stop a run at a step boundary and say why.

```
24  step 2  tool.call        tether.budget.amend {"field":"max_usd","to":1.0}
25  step 2  policy.decision  allow (seq 24, no rule)
26  step 2  budget.amend     max_usd from 0.35 to 1.0 by operator, note "nearly there"
27  step 2  tool.result      ok, 0 ms, "amend of max_usd to 1.0 by operator, from 0.35"
28  step 2  budget.tick      0 tokens, $0.2000/1, 17 s, 2/20 tool calls
```

The policy file is not rewritten. The limit in force at any event is the
last `budget.amend` of that limit before it, or the policy's, and replay
reads it the same way.

An amend is for a run that is going. A run that has already halted on its
budget is given other limits with `tether resume --policy`. The command
exits 0 if the amend was allowed, 1 if policy refused it and 2 if it could
not be asked for.

## A fork

```sh
tether fork .tether/run_1798410692628_0.jsonl --at 3 --policy half.toml \
    --note "would half have done?"
```

A fork is a new run from the end of a step of another. It keeps the
parent's steps 1 to `--at` and goes live at the next one. The parent is
only read.

```
forked run_1798410692628_0 after step 3 as run_1798410748098
trace: .tether/run_1798410748098.jsonl
workspace: .tether/run_1798410748098.workspace
note steer-1798410748133-2 recorded
halted: budget exceeded: max_usd (0.5 of 0.5)
```

The fork has a trace of its own beside the parent's and holds no copy of
the steps it keeps. Its first event names the parent, the last event it
keeps and the parent's hash there:

```
0  step 3  run.created  run run_1798410748098, 4 tools, forked from run_1798410692628_0 after step 3 (its seq 38, blake3:4811baa8...)
```

`tether verify` on the fork checks the parent up to that event, and
`tether pack` puts the kept part in the tar. The fork starts with what the
parent had used of its budgets by the end of the step. Without `--policy`
it is held to the parent's policy with the amends made up to there; with
one, all four limits are that file's. `tether diff parent.jsonl fork.jsonl`
shows where the two part.

**The plain-loop limit.** The live half of a fork is not your agent. Tether
does not run your agent's program again: it carries the fork on with its
own plain loop, the one `tether resume` uses, which asks the model, runs
the sandbox and MCP tools the model asks for, feeds the results back, and
stops when the model asks for none. So:

- Anything your program does between calls beyond passing results back
  does not happen in a fork: its own prompts, its retries, its stopping
  rules, its memory.
- A fork cannot be steered. Nothing in the plain loop asks for notes, and
  Tether will not splice one into a model request. `--note` records why the
  fork was made, as a `steer.note` on the fork, and is read to no model.
- A run whose agent ran its own tools cannot be forked at all, since
  nothing could run them again. That is every `tether run --endpoint` run.
- Everything after the fork point is live. Fork the same run twice at the
  same step and the two can differ.
- A fork's trace cannot be replayed yet. `inspect`, `verify`, `diff`,
  `pack`, `resume` and a fork of the fork all work.

`tether fork` exits 0 if the fork finished, 1 if it halted and 2 if it
could not be made.

**The other kind of fork: your program, run again.** From 0.9, `--rerun`
with your agent's command after `--` lifts the first two of those:

```sh
tether fork .tether/run_1798489285829_0.jsonl --at 3 --rerun --policy half.toml \
    --note "Say what each change is for." -- python agent.py
```

```
step 1: write_file changes.txt
step 2: write_file notes.md
step 3: exec
step 4: read a note from operator: Say what each change is for.
step 4: write_file notes.md
halted: run halted: budget exceeded: max_usd (0.5 of 0.5)
forked .tether/run_1798489285829_0.jsonl after step 3, with the program run again
trace: .tether/run_1798489551519_0.jsonl
steps 1 to 3 were answered from the recording at no cost (3 model requests), and 2 were made live
note steer-1798489552055-1 recorded at the fork point and read
halted: budget exceeded: max_usd (0.5 of 0.5)
```

The program is started as [`tether rerun`](cli.md) starts it and answered
from the recording for steps 1 to `--at`: no provider is called and no tool
runs. At the end of that step the run is forked, and from the next step it
is your program that asks, against the live model and real tools.

| | plain fork | `--rerun` fork |
| --- | --- | --- |
| What carries it on | Tether's plain loop | your program |
| Steps 1 to `--at` | kept by reference to the parent's trace | made again by your program and answered from the recording, in the fork's own trace |
| `--note` | recorded as the reason, read to no model | recorded at the fork point and handed to your program at its next `run.steer()` |
| Steered afterwards | no | yes, with `tether steer`, once it is past the fork point |
| `--policy` | the fork's from its first event | the recording's up to the fork point, the fork's from there |
| `tether replay` of the fork | refused | works: the trace is complete on its own |
| Needs | the parent's trace beside it | the program, and that it asks the same things up to the step |

What it asks of your program is what a [rerun](cli.md) asks: the same
requests in the same order up to the fork point. A program that asks
something else before the end of step `--at` did not get there. The run is
halted as `diverged` where it left the recording, the fork is not made and
`tether fork` exits 2; it is never carried on live from an earlier place
than the one you asked for. Otherwise the exit status is your program's.

The fork point is in the fork's own trace, as a `run.state` of `running`
with the reason `forked`, then a `budget.tick`, then the note:

```
28  step 3  run.state  running: forked, under a changed policy
```

The budgets go on from what the kept steps used, as in a plain fork, so a
`--policy` with a limit below that halts the fork before its first live
request. The note needs a program that reads notes: one whose run was made
`steerable`. A run whose agent ran its own tools still cannot be forked,
either way. The whole account is in [Replay](REPLAY.md#fork).

**A launched run needs no command.** A run made by [`tether
launch`](#a-launch) says which `[[agent]]` table it was launched from, and
the table has the command, so the daemon can start it again itself:

```sh
tether fork .tether/run_1798489285829_0.jsonl --at 3 --rerun \
  --task "Fix the failing test in parser." --note "Leave the fixtures alone."
```

With no command after `--`, the daemon starts the table's program as a
launch does, in `--config` (default `tether.toml`), and this waits for the
fork to end; what the program prints is in `<fork>.log`. The trace has the
SHA-256 of the task and not its text, so the task is given again with
`--task` and checked against the hash: another task is refused. With none,
the program is started with an empty task, and unless the parent had none
either it will ask something else at once and the fork halts as diverged.
The fork records its own launch: its `run.created` has a `launched_from`
with who asked this time, and the launch goes through the fork's policy as
`tether.launch` before the program is started. If the table is gone from
the file, or the run was never launched, it is refused and says which; a
run started with the SDK or `tether run` is forked with `--rerun` only
where its command is, by giving it. On the daemon this is `Fork` with
`rerun`, and `RunSummary.rerunnable` says which runs have a program to
start. A paired phone asks for the same with `Fork.rerun`, from
`remote.proto` 0.5.0.

## A launch

```toml
[[agent]]
name = "fixer"
command = "python3"
args = ["agents/fixer.py", "--careful"]
reports_tools = true
```

```sh
tether agents
tether launch fixer --task "Fix the failing test in parser."
```

An `[[agent]]` table in `tether.toml` names a program that can be started
as a new run by its name. The command line is the file's. A launch carries
a name and a task and nothing else: the task reaches the program in its
environment, as `TETHER_TASK`, and is put into no argument, so nothing a
launch sends can become part of a command.

The launch goes through the new run's own policy before anything is
started, as the call `tether.launch`. Refused, and the run is finished
there with nothing started. The task is not recorded: `run.created` has
`launched_from` with the table's name, who launched it and the task's
SHA-256. Every key of the table, and what the program is given, is in the
[policy reference](policy-reference.md#agent).

## Policy

The four are calls like any other to a rule, on the server `tether`:

```toml
[[rule]]
name = "no-notes"
match = { tool = "tether.steer" }
action = "deny"
reason = "nobody talks to this run while it works"

[[rule]]
name = "keeps-its-budget"
match = { tool = "tether.budget.amend" }
action = "deny"
```

With no rule a call on `tether` is allowed and nobody is asked: it comes
from the operator credential, which the agent never holds, so there is
nobody further to ask. A rule that says `ask` refuses it, with a reason
that starts `ask_unsupported`. A catch-all `deny` at the end of a file
refuses these too. The details are under
[The `tether` server](policy-reference.md#the-tether-server).

A refusal is recorded like an allow: the `tool.call`, the
`policy.decision` and a failed `tool.result` that says who asked. Under
`tether replay --policy` a recorded note or amend is put to the new policy
again, and `tether diff --decisions` names the ones it would have refused.

## From a phone

`tether-link` serves all four to a paired phone from `remote.proto` 0.3.0
on (`Steer`, `AmendBudget`, `Fork`, `Launch`), 0.4.0 lists what a
project can launch, and 0.5.0 lets a `Fork` be the agent's program run
again. Each request is signed on the phone with the key made
at pairing, checked by the link before it reaches the daemon, and recorded
with the device: `by` is `link:<device>` where the terminal's is
`operator`, and the event carries the device's id, its signature and the
algorithm.

A phone can do less than the terminal, on purpose:

- **It cannot change a policy.** A phone's `Fork` has no policy: the fork
  is held to its parent's. To try a fork under other limits, fork and then
  amend, or use `tether fork --policy` at the terminal.
- **Its fork always says why.** The note is the event of a fork that
  records who made it, so a phone cannot leave it out.
- **It cannot run a command it chose.** A `Launch` names a table of the
  project's own `tether.toml` and gives a task; the command line is the
  file's.
- **It cannot do what the policy refuses.** A `deny` on `tether.steer`,
  `tether.budget.amend` or `tether.launch` refuses a phone as it refuses
  the terminal.
- **It cannot steer a run that does not read notes, or fork one that ran
  its own tools.** The app is told which runs take which
  (`RunSummary.steerable` and `forkable`), so it can grey the control.
- **It can have a program run again only for a launched run.** A `Fork`
  with `rerun` starts the command of the `[[agent]]` table the run was
  launched from, in the project's own `tether.toml`, and nothing else
  (`RunSummary.rerunnable`). A run started at a terminal is forked that
  way only at a terminal, where its command is. The request is signed as
  a kind of its own with the task in it, so a plain fork's signature never
  starts a program.

The phone app and the hosted relay are built in a separate, closed
repository and are not released. What is in this repository, and tested end
to end against a stand-in phone, is the link's side: see
[Watching a run from your phone](remote-phone.md) and
[Remote](REMOTE.md#v08-it-steers).

## Try it

The [steers example](https://github.com/chizy7/tether/tree/master/examples/steers)
is the run in the recording: a slow scripted agent with a budget it runs
into, to steer, amend and fork by hand. No API key. Its "Run it again"
section makes the other kind of fork, with the agent's program in it and a
note the program reads, and reruns the agent with one line changed:

![One line of an agent is changed. tether rerun plays three steps from the recording and stops at the fourth with the message that differs, tether fork with rerun starts the agent again and it reads a note at step 3, tether inspect shows both traces name the recording as a rerun, and tether eval with rerun shows which of twenty tasks still ask what they asked](media/reruns.gif)

What each of these writes to the trace, field by field, is in the
[trace format](TRACE_FORMAT.md): [budget amends](TRACE_FORMAT.md#budget-amends),
[steering notes](TRACE_FORMAT.md#steering-notes), [forks](TRACE_FORMAT.md#forks)
and [launched runs](TRACE_FORMAT.md#launched-runs).
