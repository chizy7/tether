# examples/steers

A slow agent with a budget it runs into, to steer, amend and fork by hand.
It is the run in the recording on
[Steering a run](../../docs/steering.md).

![Above, a scripted agent works through six steps. Below, tether steer posts a note the agent reads at its second step, tether budget amend raises max_usd before the fourth step would have halted the run, tether inspect shows both in the trace, and tether fork starts the run again from step 3 under half the budget](../../docs/media/steers.gif)

- `agent.py` is the raw loop of [raw-loop-py](../raw-loop-py), with a pause
  before each step so that there is time to act on it. It creates its run
  `steerable` and asks for its notes before every model call. At its fourth
  step it asks the model to look over one file, which is the line of it the
  rerun below changes.
- `script.json` is the model, played by the `fake` adapter, so no API key
  is needed. Each reply costs ten cents (`usd_per_call`) and the run needs
  six of them. The tools are real and run in the sandbox.
- `tether.toml` allows the file tools and a few read-only commands, and
  gives the run $0.35. Left alone it halts at its fourth step.
- `whole.toml` is the same rules with $1, room for all six replies: the
  policy a run is recorded under to be [run again](#run-it-again).
  `skipped.json` is what the scripted model says to a fork made at step 2
  with a note to skip the check.
- `half.toml` is the policy the fork is tried under: the same rules and
  $0.50. `rest.json` is the scripted model's replies from step 4 on, which
  is what a fork at step 3 still has to ask for.

## Run it

Build the binaries and install the SDK once, from the repo root:

```
cargo build -p tetherd -p tether-cli
pip install -e sdks/python
export PATH="$PWD/target/debug:$PATH"
```

In one terminal, start the agent. It prints its run id first:

```
cd examples/steers
python agent.py --pace 6
```

In another, in the same directory, while it works:

```
RUN=$(basename .tether/run_*.jsonl .jsonl)
tether steer $RUN "Say what each change is for." --dir .tether
tether budget amend $RUN --max-usd 1 --note "nearly there" --dir .tether
```

The agent prints `read a note from operator: ...` at its next step, and
with the budget raised it goes on past step 4 to the end. Without the
amend it stops there:

```
halted: run halted: budget exceeded: max_usd (0.4 of 0.35)
```

What the trace has of the two:

```
tether inspect .tether/$RUN.jsonl | grep -A4 'tether\.'
```

```
10  step 1  tool.call        tether.steer {"text":"Say what each change is for."}
11  step 1  policy.decision  allow (seq 10, no rule)
12  step 1  steer.note       steer-1798410701425-1 by operator: "Say what each change is for."
13  step 1  tool.result      ok, 0 ms, "note steer-1798410701425-1 posted by operator"
14  step 1  steer.read       the agent took steer-1798410701425-1
--
24  step 2  tool.call        tether.budget.amend {"field":"max_usd","to":1.0}
25  step 2  policy.decision  allow (seq 24, no rule)
26  step 2  budget.amend     max_usd from 0.35 to 1.0 by operator, note "nearly there"
27  step 2  tool.result      ok, 0 ms, "amend of max_usd to 1.0 by operator, from 0.35"
28  step 2  budget.tick      0 tokens, $0.2000/1, 17 s, 2/20 tool calls
```

## Fork it

Once the run is over, start it again from the end of step 3 under half the
budget:

```
tether fork .tether/$RUN.jsonl --at 3 --policy half.toml --script rest.json \
    --note "would half have done?"
FORK=$(ls -t .tether/*.jsonl | head -1)
tether inspect $FORK | head -1
tether diff .tether/$RUN.jsonl $FORK
```

The fork keeps the parent's three steps by reference, goes live at the
fourth, and halts at the fifth on `max_usd (0.5 of 0.5)`. Its first event
names the parent, and `tether diff` reads the pair as two whole runs.

The fork's live half is Tether's plain loop and not `agent.py`: there is no
pause between its steps and nothing in it reads notes, which is why the
`--note` is recorded and not delivered. `--script` is only there because
the model is scripted; with a real model a fork asks the real model.

## Run it again

The fork above is carried on by Tether's loop. `--rerun` makes one out of
`agent.py` itself, and `tether rerun` puts a changed agent to a recording.
Both need a run that got to its end, so record one with room for all six
replies:

```
rm -rf .tether
python agent.py --pace 0 --policy whole.toml
RUN=$(ls .tether/run_*.jsonl)
```

`agent.py` has one line that is the agent's own and not the model's: at its
fourth step it asks the model to look over `REVIEW`. Change it, and run the
program again on the recording:

```
sed -i.orig 's/^REVIEW = "notes.md"/REVIEW = "changes.txt"/' agent.py
tether rerun $RUN --dir .tether -- python agent.py --pace 0
```

```
step 1: write_file changes.txt
step 2: write_file notes.md
step 3: exec
halted: run halted: diverged: model request 4 has no recorded response: message 9 of 9 differs from the recording
3 of 4 model requests answered from the recording at no cost
left the recording and stopped: model request 4 has no recorded response: message 9 of 9 differs from the recording
```

Three steps came from the recording, with no model call and no tool run,
and the fourth is the one the changed line touches. Now a fork with the
agent in it, from the end of step 2, with a note:

```
tether fork $RUN --at 2 --rerun --note "skip the tests" --script skipped.json \
    -- python agent.py --pace 0
```

```
step 1: write_file changes.txt
step 2: write_file notes.md
step 3: read a note from operator: skip the tests
step 3: write_file notes.md
Release notes are in notes.md. The check was skipped, as asked.
```

The agent read the note at its third step, which is its first live one.
`skipped.json` is what the scripted model says from there; a real model
would be asked. Both new traces name the recording in their first event:

```
tether inspect $(ls -t .tether/*.jsonl | head -1) | head -1
```

```
0  step 0  main  run.created  run run_1798673894889_0, 4 tools, a rerun answered from run_1798673857395_0 (parent.mode = "rerun"; ...
```

Put `agent.py` back with `mv agent.py.orig agent.py`.

![One line of an agent is changed. tether rerun plays three steps from the recording and stops at the fourth with the message that differs, tether fork with rerun starts the agent again and it reads a note at step 3, tether inspect shows both traces name the recording as a rerun, and tether eval with rerun shows which of twenty tasks still ask what they asked](../../docs/media/reruns.gif)

`reruns.tape` renders that recording. It works in copies of this example
and of [replays](../replays) under `/tmp/tether-reruns`, so that it can
change a line of each agent and leave the checkout alone; its last part is
`tether eval --rerun` over the twenty recordings of the replays example.

## Try a refusal

Add this to `tether.toml` and run it again. The note is refused, the trace
records the refusal, and `tether steer` exits 1:

```toml
[[rule]]
name = "no-notes"
match = { tool = "tether.steer" }
action = "deny"
reason = "nobody talks to this run while it works"
```

`demo.tape` renders the recording with [vhs](https://github.com/charmbracelet/vhs)
and tmux; the commands are at the top of the file. Everything in it is done
at a terminal. A paired phone does the same things through `tether-link`,
signed by the device, and the recording does not show one.
