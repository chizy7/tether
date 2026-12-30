"""The demo's agent, on its own, for `tether eval --rerun`.

`demo.py` records this agent on twenty tasks and leaves them as a suite.
`tether eval <suite> --rerun -- python agent.py` starts this program once
for each recording, tells it which task it is on in `TETHER_EVAL_TASK`, and
answers what it asks from that task's recording, so what is checked is the
agent as it is in `demo.py` today. Change `PROMPT` or the loop there and the
table says at which step each task stopped being the recorded one.

Add `--model anthropic` for a suite recorded with it: the model and its
parameters are part of each request, and have to be the ones recorded.
"""

from __future__ import annotations

import argparse
import json
import os
import sys

import tether
from demo import ANTHROPIC, HERE, agent


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--model", choices=["fake", "anthropic"], default="fake")
    args = parser.parse_args()
    name = os.environ.get("TETHER_EVAL_TASK")
    if not name:
        sys.exit("TETHER_EVAL_TASK is not set: this is run by `tether eval --rerun`")
    tasks = {task["id"]: task["task"] for task in json.loads((HERE / "tasks.json").read_text())}
    if name not in tasks:
        sys.exit(f"tasks.json has no task {name!r}")
    if args.model == "anthropic":
        model, params = ANTHROPIC["model"], ANTHROPIC["params"]
    else:
        model, params = "fake-1", {}

    # Under a rerun the run is already made, and this takes it: the policy
    # and the provider are the recording's, whatever is passed here.
    with tether.Run(policy=HERE / "tether.toml") as run:
        try:
            run.finish(agent(run, model, params, tasks[name]))
        except tether.Halted:
            pass  # The trace says why, and so does the table.
    return 0


if __name__ == "__main__":
    sys.exit(main())
