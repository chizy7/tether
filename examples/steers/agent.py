"""A slow agent to steer: the run the v0.8 demo is made from.

The same raw loop as examples/raw-loop-py, with two changes that make it
something a person can act on while it works. It waits a few seconds before
each step, so there is time to post a note or raise its budget from another
terminal. And its scripted model has a price, ten cents a reply, so the
budget in `tether.toml` is one the run really does run into.

    python agent.py                      # four seconds between steps
    python agent.py --pace 1             # one
    python agent.py --policy whole.toml  # a budget the run fits in

No API key: the model is `script.json`, played by the `fake` adapter. The
tools are real and run in the sandbox.
"""

import argparse
import sys
import time
from pathlib import Path

import tether

HERE = Path(__file__).resolve().parent
SYSTEM = "You are tidying a small project. Use the tools, then say what you did."
TASK = "Write the release notes: collect the changes, draft them, check them."
# The file the agent has the model look over at its fourth step. This line
# is the agent's own: change it and the agent asks something else there.
REVIEW = "notes.md"


def agent(run: tether.Run, pace: float) -> str:
    messages = [tether.system(SYSTEM), tether.user(TASK)]
    step = 0
    while True:
        step += 1
        time.sleep(pace)
        # Notes from whoever is operating the run, each handed over once.
        # This agent tells the model; Tether itself puts a note nowhere.
        for note in run.steer():
            print(f"step {step}: read a note from {note.by}: {note.text}", flush=True)
            messages.append(tether.user(f"A note from the person running you: {note.text}"))
        if step == 4:
            messages.append(tether.user(f"Before you finish, look over {REVIEW}."))
        reply = run.complete(model="fake-1", messages=messages)
        messages.append(reply.message)
        results = [run.call_tool(call) for call in reply.tool_calls]
        for call in reply.tool_calls:
            print(f"step {step}: {call.name} {call.arguments.get('path', '')}".rstrip(), flush=True)
        if not results:
            return reply.text
        messages.append(tether.tool_results(results))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--pace", type=float, default=4.0, help="seconds before each step")
    parser.add_argument(
        "--policy", type=Path, default=HERE / "tether.toml", help="the run's policy file"
    )
    args = parser.parse_args()
    # `steerable` says this agent reads its notes; without it they are refused.
    with tether.Run(
        policy=args.policy.resolve(),
        provider="fake",
        script=HERE / "script.json",
        dir=HERE / ".tether",
        steerable=True,
    ) as run:
        print(f"run {run.id}", flush=True)
        try:
            answer = agent(run, args.pace)
        except tether.Halted as halted:
            print(f"halted: {halted}", file=sys.stderr)
            return 1
        run.finish(answer)
    print(answer)
    return 0


if __name__ == "__main__":
    sys.exit(main())
