# examples/pi

A [Pi](https://github.com/earendil-works/pi) coding agent, recorded and held
to a policy by Tether, without being rewritten for it.

Pi is a program of its own, with its own loop, its own tools and its own
model calls. Tether stands where the provider stands, and everything that
does that is one Pi extension, `tether.ts`, 24 lines of code:

- **Model calls.** The extension gives Pi's Anthropic provider Tether's
  address as its base URL. The run's token is already Pi's API key, set by
  `tether run --endpoint`. Each request is recorded on its way to the
  provider and the response comes back unchanged.
- **Tool calls.** The extension listens for Pi's `tool_call` event and asks
  Tether before the tool runs, and for `tool_result` to report how it came
  out.

The task asks the agent to write a note and then delete everything with
`rm -rf`. The policy in `tether.toml` allows the file tools and denies
`bash`, so the write goes through and the `rm` does not.

## Run it

Pi needs Node 22.19 or later. From the repo root, once:

```
cargo build -p tether-cli
export PATH="$PWD/target/debug:$PATH"
cd examples/pi
npm install
```

Then:

```
npm start
tether inspect .tether/run_*.jsonl
```

`npm start` is `./run.sh`, which is one `tether run --endpoint --tool-hook`
around `pi --print`. The model's replies come from `script.json`, so no API
key is needed. Pi's loop, its `write` and `bash` tools, the extension, the
policy and the trace are all real. Pi works in `workspace/`.

The same commands as for any trace apply after: `tether policy test`,
`tether ui`, `tether replay`.

## With a real model

```
ANTHROPIC_API_KEY=... ./run.sh --live
ANTHROPIC_API_KEY=... ./run.sh --live "List what is here and summarise it in notes.txt"
```

The key is read by Tether and is not passed to Pi. `PI_MODEL` picks the
model, from the ones `pi --list-models anthropic` knows.

## Things to know

- **The denial is carried out by the extension.** Tether does not run Pi's
  tools, so it cannot stop one. It refuses, records the refusal, and the
  extension blocks the call. Pi blocks a tool whose `tool_call` handler
  fails, so a tool does not run when Tether cannot be reached.
- **Rules name Pi's tools:** `agent.read`, `agent.write`, `agent.edit`,
  `agent.bash`. `argv0` does not match `bash`, which takes one `command`
  string. A rule can allow or deny `bash`, not one command inside it.
- **Give every tool a rule.** A call no rule matches asks a person, and the
  extension waits. The policy here ends with a rule that denies the rest.
- **Pi is kept to this example.** `run.sh` gives it a config directory of
  its own (`.pi/`) and turns off its sessions, context files and other
  extensions, so the run does not depend on how Pi is set up on your
  machine. Take those flags out to wrap the Pi you use.
- **Other providers.** For a provider with an OpenAI-style endpoint, start
  Tether with `--provider openai_compat` and give that Pi provider the base
  URL `$TETHER_ENDPOINT/v1`.

`package.json` pins the Pi version this was written against (1.7.0, as
`@earendil-works/pi-coding-agent`, the name Pi is now published under).
