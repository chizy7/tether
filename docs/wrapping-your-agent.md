# Wrapping your agent

Tether does not run your agent's loop. It answers two things the loop asks
for, a model turn and a tool call, and records both. There are three ways to
hand it those two things, from least to most code.

| Route | Code change | What the trace holds | Replay |
| --- | --- | --- | --- |
| `tether run --endpoint` | None; an environment variable | Every model call. Tool calls too, with `--tool-hook` and a hook in the framework | Model calls from the recording; tools from the recording when hooked |
| SDK, two call sites | Two lines, where you called the provider and where you ran a tool | Everything, and the tools run in Tether's sandbox | Everything |
| Rust, in process | `tether_core::Run` | Everything | Everything |

Pick the first when the agent is a framework you do not control. Pick the
second when the loop is yours.

## Route 1: Tether as the model endpoint

```sh
tether run --endpoint --policy tether.toml -- python agent.py
```

Tether creates a run, starts the program, and gives it Tether as its model
provider through the environment variables the provider's SDK already reads:
`ANTHROPIC_BASE_URL` and `ANTHROPIC_API_KEY`, or with `--provider
openai_compat` the `OPENAI_` pair. The key the program sees is a per-run
token; the real key stays with Tether. Every request is recorded on its way
to the provider and the response comes back unchanged, streaming included.

That records model calls. Tool calls happen inside the program, where Tether
cannot see them, so a run made this way is `model_only` unless the framework
has a tool hook. With `--tool-hook`, the program asks `POST /v1/tool_calls`
before each tool and reports `POST /v1/tool_results` after, so policy
decides on them and the trace holds them. Two frameworks are wired up as
examples:

- [Claude Agent SDK](https://github.com/chizy7/tether/tree/master/examples/claude-agent-sdk):
  `PreToolUse` and `PostToolUse` hooks, 28 lines, one `hooks=` argument.
- [Pi](https://github.com/chizy7/tether/tree/master/examples/pi): an
  extension on Pi's `tool_call` event.

In the trace, the program's tools appear under the server `agent`, so rules
name them `agent.Bash`, `agent.Write` and so on. Tether refuses and records;
the hook carries the refusal out, since the tool is the program's own.

A model-only run still replays: every model request is answered from the
recording, which is enough to re-ask "what would this prompt have done" with
`replay --system`.

## Route 2: the SDK

Keep your loop. Replace the provider call with `run.complete` and the tool
dispatch with `run.call_tool`. Tools then run in Tether's sandbox, or on an
MCP server the policy names, and every call goes through policy.

Python (`pip install tether-agents`):

```python
import tether

with tether.Run(policy="tether.toml") as run:
    messages = [tether.user("Write hello.txt, then show me what is in it.")]
    while True:
        reply = run.complete(model="claude-opus-5-5", messages=messages)
        messages.append(reply.message)
        if not reply.tool_calls:
            run.finish(reply.text)
            break
        results = [run.call_tool(call) for call in reply.tool_calls]
        messages.append(tether.tool_results(results))
```

TypeScript (`npm install tether-agents`):

```ts
import { Run, toolResults, user } from "tether-agents";

const run = await Run.start({ policy: "tether.toml" });
const messages = [user("Write hello.txt, then show me what is in it.")];
for (;;) {
  const reply = await run.complete({ model: "claude-opus-5-5", messages });
  messages.push(reply.message);
  if (reply.toolCalls.length === 0) {
    await run.finish(reply.text);
    break;
  }
  const results = [];
  for (const call of reply.toolCalls) results.push(await run.callTool(call));
  messages.push(toolResults(results));
}
run.close();
```

Both are thin clients for the daemon, `tetherd`, over gRPC on a Unix
socket. `Run` starts the daemon if none answers; it exits a few seconds
after its last run. `run.tools` is the merged list the policy produced,
each entry with the server that owns it. The provider key comes from the
daemon's environment (`ANTHROPIC_API_KEY`, or `OPENAI_BASE_URL` and
`OPENAI_API_KEY` with `provider="openai_compat"`); a `script=` stands in for
the model so tests need no key.

### Reading notes

Someone watching a run can post it a note, from a terminal with
`tether steer <run> "text"` or from a paired phone. Tether never puts a
note into a model request: that would be Tether deciding what your agent
is told. The loop asks for its notes and decides where they go.

Say so when the run is created, and ask wherever the loop can act on a
note. Before each model call is the usual place:

```python
with tether.Run(policy="tether.toml", steerable=True) as run:
    messages = [tether.user("Write hello.txt, then show me what is in it.")]
    while True:
        for note in run.steer():
            messages.append(tether.user(f"A note from the person running you: {note.text}"))
        reply = run.complete(model="claude-opus-5-5", messages=messages)
        ...
```

```ts
const run = await Run.start({ policy: "tether.toml", steerable: true });
for (;;) {
  for (const note of await run.steer()) {
    messages.push(user(`A note from the person running you: ${note.text}`));
  }
  const reply = await run.complete({ model: "claude-opus-5-5", messages });
  // ...
}
```

`run.steer()` returns the notes posted since the last call, oldest first,
each once, and an empty list when there are none, in which case nothing is
written to the trace. Each note has `text`, `by` (`operator`, or
`link:<device>` for a phone) and an `id`. A posting goes through policy as
the call `tether.steer`, so a policy can refuse notes; see
[the `tether` server](policy-reference.md#the-tether-server). What the
trace records is in
[TRACE_FORMAT.md](TRACE_FORMAT.md#steering-notes). Notes are one of the
things a person can do to a run while it works;
[Steering a run](steering.md) has the others: raising a budget, forking a
run from a step, and launching a program by name.

`steerable` is a promise that the loop reads. A run created without it
refuses notes, so nobody writes to an agent that is not listening. That is
why a Route 1 run cannot be steered: a program that only knows a base URL
has no way to ask. The same goes for a run carried on by `tether resume`,
which is Tether's own plain loop and not your agent.

The three raw-loop examples
([Rust](https://github.com/chizy7/tether/tree/master/examples/raw-loop),
[Python](https://github.com/chizy7/tether/tree/master/examples/raw-loop-py),
[TypeScript](https://github.com/chizy7/tether/tree/master/examples/raw-loop-ts))
read their notes this way; run one with `--steer "text"` to see a note
arrive.

The [OpenAI Agents SDK example](https://github.com/chizy7/tether/tree/master/examples/openai-agents-sdk)
shows the same two call sites inside a framework that exposes them: its
`Model` interface and function tools, about forty lines.

### Making an agent rerunnable

`tether rerun <run>.jsonl -- python agent.py` starts your program again and
answers it from a recording of an earlier run of it; `tether fork --rerun`
and `tether eval --rerun` are built on the same thing. Nothing is added to
the program for it. The first `Run` it makes is the run that is answered
from the recording, whatever arguments it is given, and `complete`,
`call_tool` and `steer` return what they returned then, with no provider
called and no tool run.

That holds for as long as the program asks what it asked before. A request
is matched to its recorded response by the content of its messages, and a
tool call to its recorded result by name and arguments. One thing asked
differently, before the recording has given all it has, is a divergence:
the run halts and `tether rerun` names the request and the message. So a
program that is to be rerun has one rule to keep: **ask the same questions
in the same order.** Three things break it, and each has a fix.

- **Time and randomness.** A date in a prompt, a random id in a file name,
  a shuffled list: the second run sends another one. The SDK has no clock
  or random source of its own to hand you a recorded value, so keep both
  out of what goes to the model, or get them through a tool. `exec` with
  `date` is a tool call, its result is in the trace, and a rerun gives the
  recorded date back. Anything unordered, a `set`, results from threads as
  they finish, is sorted before it goes into a message.
- **The world read by the program itself.** `os.listdir`, a hostname, a
  temporary path, a file read with `open`: these read today's machine. Read
  them through the run's tools (`list_dir`, `read_file`, `exec`), which
  return what was recorded. A directory listing is the usual one: taken
  with `list_dir` it comes back as it was, in the order it was.
- **Order.** Two tool calls swapped still match, since each is matched by
  what it asks. But their results then go back to the model in another
  order, and the next request differs. Run the calls of a reply in the
  order the reply has them.

A change you made on purpose is a divergence too, and that is the use of
it: the rerun plays every step before your change at no cost and stops at
the first request the change touches. `--live-after-divergence` carries on
from there against the model.

A rerun is for a program whose tools Tether runs, which is every program on
this route. A Route 1 run is refused: that program runs its own tools, and
run again it would run them again for real while its model calls were
answered from the recording. [How replay works](REPLAY.md#re-running-the-agent)
has what a rerun does at the end of a recording and at a fork.

## Route 3: Rust, in process

`tether_core::Run` is what the daemon wraps, `run.take_steers()` for notes
included. An agent written in Rust links it directly; the [raw-loop example](https://github.com/chizy7/tether/tree/master/examples/raw-loop)
is the whole pattern in one file.

## What the agent sees

Whichever route, the agent is never told it is being watched. A denied tool
call comes back as an ordinary failed result with the reason; an `ask` that
nobody answers halts the run, which can be resumed once someone does, from
the terminal or [from a paired phone](remote-phone.md). The
policy, the sandbox backend and the tool list are all recorded in the
trace's first event, so a trace is its own explanation.
