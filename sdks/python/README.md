<p align="center">
  <img alt="Tether" src="https://raw.githubusercontent.com/chizy7/tether/master/assets/tether-logo-black.png" width="130">
</p>

# tether-agents

Python client for [Tether](https://github.com/chizy7/tether/tree/master/README.md). Your agent keeps its own loop;
it calls `run.complete` where it called its provider SDK and `run.call_tool`
where it ran a tool, and Tether does the rest: policy, sandbox, budgets and
the trace.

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

A complete example is in [examples/raw-loop-py](https://github.com/chizy7/tether/tree/master/examples/raw-loop-py).

## Install

```
pip install tether-agents
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/chizy7/tether/releases/latest/download/tether-cli-installer.sh | sh
```

The second line installs the `tether` binary, which carries the daemon the
SDK talks to. The SDK and the binary should be the same version.

To work on the SDK, from a checkout of the repository:

```
pip install -e sdks/python
cargo build -p tetherd          # the daemon the SDK talks to
export PATH="$PWD/target/debug:$PATH"
```

## How it works

The SDK is a thin client for the daemon, `tetherd`, over gRPC on a Unix
socket. Each method is one request and nothing in the SDK decides anything.

`tether.Run(...)` connects to the socket and starts a run. If no daemon
answers, it starts one: `$TETHERD` if set, else `tetherd` or `tether daemon`
from `PATH`. The daemon logs to `tetherd.log` beside the socket and exits by
itself a few seconds after its last run.

If the socket path is too long, pass a shorter path with `socket=` or set
`TETHER_SOCKET`. The daemon needs room for both the socket path and a
temporary path in a private subdirectory. The run directory can stay where it is.

| | |
| --- | --- |
| `Run(policy=, provider=, script=, dir=, workspace=, agent=, betas=, steerable=, socket=)` | Start a run. `provider` is `"anthropic"`, `"openai_compat"` (any server with an OpenAI-style `/chat/completions`, set by `OPENAI_BASE_URL` and `OPENAI_API_KEY`) or, with `script`, `"fake"`. `steerable=True` says the loop reads its notes; without it the run refuses them |
| `run.tools` | The tools the run offers |
| `run.complete(model=, messages=, tools=, params=)` | One model turn. Returns a `Reply` |
| `run.call_tool(call)` | Run a tool the model asked for. Returns a `ToolResult` |
| `run.steer()` | The notes posted to the run since the last call (`tether steer`, or a paired phone), as a list of `Note` with `text`, `by` and `id`; empty when there are none. Tether adds them to nothing: the loop decides where they go |
| `run.finish(outcome)` | The agent is done |
| `run.halt()` | Trip the run's kill switch |
| `run.answer(subject_seq, allow)` | Answer a policy ask, from another thread |
| `run.answer_token` | The secret that answers this run's asks. Give it to whatever approves calls |
| `tether.answer(run_id, answer_token, subject_seq, allow)` | Answer an ask of a run made elsewhere, with its answer token and nothing else |
| `run.events()` | Iterate the trace as it is written |
| `run.id`, `run.trace_path` | The run's id and where its trace is |

Used as a context manager, a run that leaves its block without a word is
finished, or halted if the block raised.

Things to know:

- Append `reply.message` to your history exactly as it is. It can hold blocks
  only the provider understands, such as reasoning blocks, which must go back
  unchanged.
- Check `reply.stop_reason` before acting. `refusal` and `max_tokens` are
  replies that are not finished answers.
- A tool call that policy denies does not raise. It comes back as a
  `ToolResult` with `is_error` set, like any other failed call.
- `tether.Halted` is raised when the run takes no more calls: a spent budget,
  an unanswered ask, the kill switch, a provider failure. Anything else the
  daemon refuses raises `tether.TetherError` with the gRPC status in `.code`.
- Arguments left unset fall back to `TETHER_POLICY`, `TETHER_DIR` and
  `TETHER_SOCKET`, which `tether run -- python agent.py` sets.

## Running it again

`tether rerun <run>.jsonl -- python agent.py` starts your program again and
answers it from a recording of an earlier run of it. Nothing changes in your
code: the first `Run(...)` the program makes is the run that is answered
from the recording, whatever arguments it is given, as for a launched
program. `complete`, `call_tool` and `steer` return what they returned in
the recorded run, with no provider called and no tool run, for as long as
the program asks what it asked then. When the recording has given all it
has, the next call is live. When the program asks something else before
that, the run halts as `diverged` and `tether rerun` says which request and
which message differs.

So a program that is to be rerun must ask the same questions in the same
order. What usually breaks that:

- **The date or the time in a prompt.** The second run sends another one.
  Leave it out, or take it from something the run recorded, such as a tool
  result.
- **A shuffled or unordered list.** Iterating a `set`, `random.shuffle`, or
  results gathered from threads as they finish. Sort before it goes in a
  message.
- **A directory listing, a hostname, a temporary path** read by the program
  itself. Read it through a tool (`list_dir`, `exec`): a tool's result is
  recorded and comes back the same, where `os.listdir` reads today's disk.
- **Tool calls made in another order.** Calls are matched by name and
  arguments, so two calls swapped still match, but the results then go back
  to the model in another order and the next request differs.

A rerun is for a program whose tools Tether runs, which is every program
that uses `run.call_tool`. A recording made through the model endpoint
(`tether run --endpoint`) is refused: that program runs its own tools, and
run again it would run them again for real.

## Develop

```
cd sdks/python
uv venv && uv pip install -e ".[dev]"
cargo build -p tetherd
.venv/bin/python -m pytest
```

The tests start a real daemon from `target/debug/tetherd` and use the
scripted model, so they need no API key. The gRPC stubs in
`src/tether/_proto` are generated and committed; regenerate them after a
change to `proto/tether.proto`:

```
uv run --no-project --with grpcio-tools sh scripts/gen_proto.sh
```
