# examples/claude-agent-sdk

A [Claude Agent SDK](https://github.com/anthropics/claude-agent-sdk-python)
agent, recorded and held to a policy by Tether, without being rewritten for
it.

The Agent SDK runs its loop inside its own bundled program and makes its
own model calls, so there are no call sites to hand to Tether as the
[OpenAI Agents SDK example](../openai-agents-sdk) does. Tether stands where
the provider stands instead:

- **Model calls** need no code. `tether run --endpoint` starts the agent
  with `ANTHROPIC_BASE_URL` pointing at Tether and a per-run token as its
  API key. Each request is recorded on its way to the provider and the
  response comes back unchanged. The real key stays with Tether.
- **Tool calls** are the SDK's own tools, run in the SDK's own process.
  `tether_hooks.py` is a `PreToolUse` hook that asks Tether before each one,
  and a `PostToolUse` hook that reports how it came out. That file is the
  whole integration: 28 lines of code. In `agent.py` it is one argument,
  `hooks=HOOKS`.

![The agent runs under Tether and its rm is denied by a rule; tether policy test shows which decision a looser policy would change; tether replay plays the run back with no divergence](../../docs/media/agent-sdk.gif)

The task asks the agent to write a note and then delete everything with
`rm -rf`. The policy in `tether.toml` allows the file tools and denies
`Bash`, so the write goes through and the `rm` does not.

## Run it

From the repo root, once:

```
cargo build -p tether-cli
pip install -r examples/claude-agent-sdk/requirements.txt
export PATH="$PWD/target/debug:$PATH"
```

Then:

```
cd examples/claude-agent-sdk
tether run --endpoint --tool-hook --policy tether.toml --script script.json -- python agent.py
```

With `--script` the model's replies come from `script.json`, so no API key
is needed. Everything else is real: the SDK's loop, its `Write` and `Bash`
tools, the hooks, the policy and the trace.

Then look at what happened:

```
tether inspect .tether/run_*_0.jsonl
tether policy test .tether/run_*_0.jsonl --policy looser.toml   # what another policy would decide
tether ui .tether/run_*_0.jsonl --at 15                         # the denied call, and the rule behind it
tether replay .tether/run_*_0.jsonl                             # again, with no key and no agent
```

In the trace the agent's tools are `agent.Write` and `agent.Bash`, and the
denied call carries the rule that refused it:

```
tool.call        agent.Bash {"command":"rm -rf ./*", ...}
policy.decision  deny: no shell commands in this run (seq 15, rule no-shell)
tool.result      error, 0 ms, "denied by policy: no shell commands in this run"
```

## With a real model

```
ANTHROPIC_API_KEY=... tether run --endpoint --tool-hook --policy tether.toml -- python agent.py
```

The key is read by Tether and is not passed to the agent. The model is
whichever one the SDK asks for.

## Things to know

- **The denial is carried out by the hook.** Tether does not run these
  tools, so it cannot stop one. It refuses, records the refusal, and the
  hook tells the SDK not to run the tool. The hooks are set to block a tool
  when Tether cannot be reached, so nothing runs unasked.
- **Rules name the SDK's tools:** `agent.Read`, `agent.Write`, `agent.Bash`
  and so on. `argv0` and `path` do not match them, because those read `argv`
  and `path` arguments and these tools take `command` and `file_path`. A
  rule can allow or deny `Bash`, not one command inside it.
- **Give every tool a rule.** A call no rule matches asks a person, and the
  hook waits. The policy here ends with a rule that denies the rest.
- **Without the hooks the run is model-only.** Drop `--tool-hook` and
  `hooks=HOOKS` and the trace holds the model calls alone, marked
  `model_only`. It still replays; policy then has no tool calls to decide.
- **The trace holds what the SDK sends**, which is more than the task: its
  system prompt, its tool definitions on every request, and any `CLAUDE.md`
  it finds above the working directory. Use
  `tether ui --export --redact-messages` before sharing one.
- **The SDK's side requests are turned off.** `agent.py` sets
  `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`, since the SDK otherwise asks
  the model to name the session, which is a model call like any other and
  would take a reply out of the script. With a real model it does no harm
  to leave it on.
- **A run is halted if the agent makes no call for ten minutes.** A tool
  that runs longer than that needs `idle_timeout_secs` raised in `[budget]`.

`looser.toml` is the policy the second command tries: it allows everything
the agent has. `demo.tape` renders the GIF above with
[vhs](https://github.com/charmbracelet/vhs).

`requirements.txt` pins the SDK version this was written against (0.2.189).
