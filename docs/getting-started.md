# Getting started

Five minutes from nothing to a trace you can read, verify and replay. No API
key: the example agent uses a scripted model, and the tools are real.

## Install

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/chizy7/tether/releases/latest/download/tether-cli-installer.sh | sh
tether --version
```

That installs the `tether` binary, which also carries the daemon the SDKs
talk to. Working from a checkout instead:

```sh
git clone https://github.com/chizy7/tether && cd tether
cargo build -p tether-cli
export PATH="$PWD/target/debug:$PATH"
```

## Run an agent

The `refuses` example is a scripted agent that writes a note, then tries to
`rm -rf` the workspace. Its policy allows writes and denies `rm`.

```sh
cd examples/refuses
tether run --script script.json --policy tether.toml
```

The agent's `rm -rf .` is refused with the rule's reason, the agent sees
that as a failed tool call and carries on, and the last line tells you where
the trace went:

```
trace: .tether/run_1795326805151.jsonl
```

## Read the trace

```sh
tether inspect .tether/run_<id>.jsonl
```

One line per event, in order: the model request, the policy decision, the
response, each tool call with its decision and result, and the budget after
each step. The denied `exec` is there with the rule that denied it and the
error result the agent saw.

```sh
tether verify .tether/run_<id>.jsonl
```

checks the hash chain and that every stored payload is present.

## Replay it

```sh
tether replay .tether/run_<id>.jsonl
tether diff   .tether/run_<id>.jsonl .tether/run_<id>.replay.jsonl
```

The replay answers every model request and tool call from the recording:
no model, no network, no cost, and the tools do not run. `diff` reports
`no divergence` because the two traces are the same run.

Now ask what a different policy would have done. Copy `tether.toml` to
`looser.toml` and change the `no-rm` rule to `action = "allow"`:

```sh
tether policy test .tether/run_<id>.jsonl --policy looser.toml
```

One row per tool call: the decision that was recorded and its rule, beside
the decision the new policy makes and its rule. The `rm` row is marked
`changed`, with its arguments under it, and the command exits 1 to say so.
To see the same thing as a run, replay under the new policy and diff the
decisions:

```sh
tether replay .tether/run_<id>.jsonl --policy looser.toml --out looser.jsonl
tether diff --decisions .tether/run_<id>.jsonl looser.jsonl
```

This replay stops early, and says so: `left the recording and stopped`. The
new policy lets the `rm` run, the recording has no result for it, and a
replay never runs a tool to find out. The diff shows the one decision that
differs, `deny` under `no-rm` in the first run and `allow` in the second.

That is the whole idea: record once, then ask what a different policy or
prompt would have done, without running anything again.

## Look at it

```sh
tether ui .tether/run_<id>.jsonl
```

opens the trace in the browser, on this machine only. Refusals, asks and
halts stand out; a click on an event shows the stored message or result.
`--at <seq>` opens on one event, and `--export` writes the page and the
trace as one HTML file you can attach to an issue.

## Next

- [Concepts](concepts.md): the five words everything else uses.
- [Wrapping your agent](wrapping-your-agent.md): the two call sites.
- [Policy reference](policy-reference.md): every key in `tether.toml`.
- [Command reference](cli.md): every command and flag.
