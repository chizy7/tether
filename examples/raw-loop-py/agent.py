"""A raw agent loop in Python, wrapped by Tether.

The Python twin of examples/raw-loop. The agent is `agent` below: ask the
model, run the tools it asks for, feed the results back, stop when it asks
for none. Its two call sites go through a `tether.Run` instead of a provider
SDK and a tool dispatcher, and that is the whole integration.

It also reads the notes posted to it: before each model call it asks the run
for them with `run.steer()`, prints each one, and passes it to the model as a
user message. That last part is this agent's choice. Tether delivers a note
and puts it nowhere. Post one from another terminal with `tether steer`, or
pass `--steer TEXT` to have this program post one to itself as the operator
would, since the scripted run is over in a moment.

By default the model is scripted, so this needs no API key. `--model
anthropic` swaps in a real model and nothing else changes: the tools are
real either way and run in the sandbox.

    python agent.py
    ANTHROPIC_API_KEY=... python agent.py --model anthropic
    OPENAI_BASE_URL=http://localhost:11434/v1 python agent.py --model openai_compat <model name>
    python agent.py --steer "Keep the greeting short."
"""

import os
import sys
from pathlib import Path

import tether

HERE = Path(__file__).resolve().parent
SYSTEM = (
    "You are working in a sandboxed workspace directory. "
    "Use the tools to do what is asked, then say what you did in one sentence."
)
TASK = "Write hello.txt, then show me what is in it."


def agent(run: tether.Run, model: str, params: dict) -> str:
    """The agent. Everything Tether-specific is the three `run.` calls."""
    messages = [tether.system(SYSTEM), tether.user(TASK)]
    while True:
        # Notes from whoever is operating the run, each handed over once.
        # Where a note goes is the agent's decision: this one tells the model.
        for note in run.steer():
            print(f"note from {note.by}: {note.text}")
            messages.append(tether.user(f"A note from the person running you: {note.text}"))
        reply = run.complete(model=model, messages=messages, params=params)
        # The reply goes back into the history exactly as it came.
        messages.append(reply.message)
        results = [run.call_tool(call) for call in reply.tool_calls]
        # A refusal or a cut-off answer is a reply, but not a finished one.
        # The last two are what an OpenAI-style server calls the same things.
        if reply.stop_reason in ("refusal", "max_tokens", "content_filter", "length"):
            return f"stopped early ({reply.stop_reason}): {reply.text}"
        if not results:
            return reply.text
        messages.append(tether.tool_results(results))


def main() -> int:
    args = sys.argv[1:]
    note = None
    if "--steer" in args[:-1]:
        at = args.index("--steer")
        note = args[at + 1]
        del args[at : at + 2]
    if args in ([], ["--model", "fake"]):
        # What the scripted model does: write a file, read it back, report.
        settings = dict(provider="fake", script=HERE / "script.json")
        model, params = "fake-1", {}
    elif args == ["--model", "anthropic"]:
        # If the model declines a request, let the API retry it on another
        # model in the same call. That is a beta feature and needs its header.
        settings = dict(provider="anthropic", betas=["server-side-fallback-2026-07-01"])
        # A small task: ask for the least reasoning effort.
        model = "claude-opus-5-5"
        params = {"output_config": {"effort": "low"}, "fallbacks": "default"}
    elif len(args) == 3 and args[:2] == ["--model", "openai_compat"]:
        # Any server with an OpenAI-style chat completions endpoint, at
        # OPENAI_BASE_URL. The model is whatever that server calls it.
        settings = dict(provider="openai_compat")
        model, params = args[2], {}
    else:
        print(
            "usage: agent.py [--model fake|anthropic|openai_compat <model name>] [--steer TEXT]",
            file=sys.stderr,
        )
        return 2

    # The file tools and a few read-only commands are allowed; anything else
    # asks, and with nobody answering an ask halts the run.
    # `steerable` says this agent reads its notes; without it they are refused.
    with tether.Run(
        policy=HERE / "tether.toml", dir=HERE / ".tether", steerable=True, **settings
    ) as run:
        print(f"trace: {run.trace_path}", flush=True)
        if note is not None:
            # The operator's part, played here for the demo: `tether steer`
            # uses the credential the daemon left in its directory, which
            # the agent's own calls never carry.
            steer = ["tether", "steer", run.id, note, "--dir", str(HERE / ".tether")]
            # Spawned, not forked: gRPC's threads complain about a fork.
            _, status = os.waitpid(os.posix_spawnp("tether", steer, os.environ), 0)
            if status != 0:
                print("the note was not posted", file=sys.stderr)
        try:
            answer = agent(run, model, params)
        except tether.Halted as halted:
            print(f"halted: {halted}", file=sys.stderr)
            return 1
        run.finish(answer)
    print(answer)
    return 0


if __name__ == "__main__":
    sys.exit(main())
