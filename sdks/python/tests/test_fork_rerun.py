"""`tether fork --rerun` with a real program: examples/steers, forked at the
end of a step with the agent's own program run again as the fork. The
scripted model, so no API key."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parents[3]
EXAMPLE = REPO / "examples" / "steers"

NOTE = "Say what each change is for."

# The agent's first request, and the same with one more word in it.
FIRST = "messages = [tether.system(SYSTEM), tether.user(TASK)]"
CHANGED = 'messages = [tether.system(SYSTEM), tether.user(TASK + " Briefly.")]'


def binary(name: str) -> Path:
    path = REPO / "target" / "debug" / name
    if not path.exists():
        pytest.fail(f"{path} is not built; run `cargo build -p tether-cli -p tetherd` first")
    return path


@pytest.fixture
def where(monkeypatch):
    """A short-lived copy of the example with one recording of it: the run
    that halts on its budget in its fourth step. Returns the directory and
    the recording."""
    tether = binary("tether")
    monkeypatch.setenv("TETHERD", str(binary("tetherd")))
    monkeypatch.setenv("PATH", f"{tether.parent}{os.pathsep}{os.environ['PATH']}")
    monkeypatch.setenv("PYTHONPATH", str(REPO / "sdks" / "python" / "src"))
    monkeypatch.setenv("TETHER_IDLE_SECS", "2")
    for name in (
        "TETHER_SOCKET",
        "TETHER_DIR",
        "TETHER_POLICY",
        "TETHER_ATTACH",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "OPENAI_API_KEY",
    ):
        monkeypatch.delenv(name, raising=False)
    pkill = shutil.which("pkill")
    with tempfile.TemporaryDirectory(prefix="tfr") as tmp:
        tmp = Path(tmp).resolve()
        for name in ("agent.py", "script.json", "tether.toml", "rest.json"):
            shutil.copy(EXAMPLE / name, tmp / name)
        agent = (tmp / "agent.py").read_text()
        assert FIRST in agent, "the example's loop has changed; so must this test"
        (tmp / "changed.py").write_text(agent.replace(FIRST, CHANGED))
        recording = run(tmp, sys.executable, "agent.py", "--pace", "0")
        assert "budget exceeded: max_usd (0.4 of 0.35)" in recording.stderr, recording.stderr
        (recorded,) = (tmp / ".tether").glob("run_*.jsonl")
        yield tmp, recorded
        if pkill:
            subprocess.run([pkill, "-f", str(tmp / ".tether" / "tetherd.sock")], check=False)


def run(where: Path, *args: str) -> subprocess.CompletedProcess:
    return subprocess.run(args, cwd=where, capture_output=True, text=True, timeout=120)


def events(trace: Path) -> list:
    return [json.loads(line) for line in trace.read_text().splitlines()]


def fork(where: Path, recorded: Path, *flags: str, program: str = "agent.py"):
    """`tether fork --at 2 --rerun` of `recorded` with the example as the
    program. Returns the finished process and the fork's trace."""
    before = set((where / ".tether").glob("run_*.jsonl"))
    done = run(
        where,
        "tether",
        "fork",
        str(recorded),
        "--at",
        "2",
        "--rerun",
        *flags,
        "--",
        sys.executable,
        program,
        "--pace",
        "0",
    )
    new = set((where / ".tether").glob("run_*.jsonl")) - before
    return done, (new.pop() if new else None)


def kinds(trace: list) -> list:
    return [event["type"] for event in trace]


def marker(trace: list) -> dict:
    """The event a run was forked at."""
    (found,) = [
        event
        for event in trace
        if event["type"] == "run.state" and event["data"]["reason"] == "forked"
    ]
    return found


def test_the_program_reads_the_note_at_the_step_after_the_fork(where):
    where, recorded = where

    done, new = fork(where, recorded, "--note", NOTE, "--script", "rest.json")

    out = done.stdout + done.stderr
    # The program went over steps 1 and 2, and at step 3 it had the note.
    assert "step 2: write_file notes.md" in done.stdout, out
    assert f"step 3: read a note from operator: {NOTE}" in done.stdout, out
    assert "steps 1 to 2 were answered from the recording at no cost (2 model requests)" in out
    assert "recorded at the fork point and read" in out
    before, after = events(recorded), events(new)

    # Up to the fork point the fork is the recording again, event for event.
    forked = marker(after)
    at = forked["seq"]
    assert forked["step"] == 2 and "policy" not in forked["data"]
    for old, again in zip(before[1:at], after[1:at]):
        assert (old["type"], old["data"], old["ts"]) == (again["type"], again["data"], again["ts"])
    assert [e["step"] for e in after[:at]][-1] == 2

    # Then the marker, its tick, the note, and the program's reading of it,
    # all before the first live request, which is step 3.
    assert kinds(after[at : at + 7]) == [
        "run.state",
        "budget.tick",
        "tool.call",
        "policy.decision",
        "steer.note",
        "tool.result",
        "steer.read",
    ]
    note, read = after[at + 4], after[at + 6]
    assert note["data"]["text"] == NOTE and note["data"]["by"] == "operator"
    assert read["data"]["ids"] == [note["data"]["id"]]
    live = next(e for e in after[at:] if e["type"] == "model.request")
    assert live["step"] == 3 and live["seq"] > read["seq"]
    # The live request has the note in it: the program put it there.
    assert len(live["data"]["messages"]) == 7

    # It names its parent and the step, and carries nothing by reference.
    parent = after[0]["data"]["parent"]
    assert parent["mode"] == "rerun" and parent["step"] == 2
    assert parent["run_id"] == before[0]["run"]
    assert before[parent["seq"]]["hash"] == parent["hash"]
    assert run(where, "tether", "verify", str(new)).returncode == 0

    # So it replays, which a plain fork's trace does not.
    replayed = where / "replayed.jsonl"
    replay = run(where, "tether", "replay", str(new), "--out", str(replayed))
    assert replay.returncode == 0, replay.stdout + replay.stderr
    assert "every request was answered from the recording" in replay.stdout
    same = run(where, "tether", "diff", str(new), str(replayed))
    assert same.returncode == 0 and "no divergence" in same.stdout, same.stdout

    # And a diff with the parent says where the two part.
    diff = run(where, "tether", "diff", str(recorded), str(new))
    assert diff.returncode == 1, diff.stdout
    assert (
        "b was forked at the end of step 2: they part there, and step 3 is its first live step"
        in diff.stdout
    ), diff.stdout


def test_a_policy_with_less_than_the_parent_spent_halts_the_fork_where_it_goes_live(where):
    where, recorded = where
    # The parent had spent $0.20 by the end of step 2.
    tight = (where / "tether.toml").read_text().replace("max_usd = 0.35", "max_usd = 0.15")
    (where / "tight.toml").write_text(tight)

    done, new = fork(where, recorded, "--policy", "tight.toml", "--script", "rest.json")

    out = done.stdout + done.stderr
    assert done.returncode != 0 and done.returncode != 2, out
    assert "halted: budget exceeded: max_usd (0.2 of 0.15)" in out
    after = events(new)
    # Steps 1 and 2 went by under the recording's own policy, untouched by
    # the limit. The fork point brings the new one in, with its text.
    forked = marker(after)
    assert forked["data"]["policy"] == tight
    assert all(e["type"] != "run.state" for e in after[2 : forked["seq"]])
    # The first tick against the new limit is the one at the fork point,
    # and the run halts on it before anything is asked live.
    tick = after[forked["seq"] + 1]
    assert tick["type"] == "budget.tick"
    assert (tick["data"]["usd_used"], tick["data"]["usd_limit"]) == (0.2, 0.15)
    assert after[-1]["data"] == {
        "state": "halted",
        "reason": "budget exceeded: max_usd (0.2 of 0.15)",
    }
    assert sum(e["type"] == "model.request" for e in after) == 2

    # The replay takes the policy up at the same place and halts the same.
    replayed = where / "replayed.jsonl"
    replay = run(where, "tether", "replay", str(new), "--out", str(replayed))
    assert "every request was answered from the recording" in replay.stdout, replay.stdout
    same = run(where, "tether", "diff", str(new), str(replayed))
    assert "no divergence" in same.stdout, same.stdout


def test_a_program_that_differs_before_the_step_is_not_forked_and_exits_2(where):
    where, recorded = where

    done, new = fork(where, recorded, "--note", NOTE, "--script", "rest.json", program="changed.py")

    out = done.stdout + done.stderr
    why = "model request 1 has no recorded response: message 2 of 2 differs from the recording"
    assert done.returncode == 2, out
    assert "not forked: the program did not get to the end of step 2" in out
    assert why in out
    after = events(new)
    # Halted as diverged in step 1, before the step asked for, with no
    # fork made, no note recorded and nothing asked live.
    assert after[-1]["data"] == {"state": "halted", "reason": f"diverged: {why}"}
    assert after[-1]["step"] == 1
    assert not [e for e in after if e["data"].get("reason") == "forked"]
    assert "steer.note" not in kinds(after)
    assert "model.response" not in kinds(after)


def test_a_plain_fork_is_what_it_was(where):
    where, recorded = where

    done = run(
        where, "tether", "fork", str(recorded), "--at", "2", "--note", NOTE, "--script", "rest.json"
    )

    out = done.stdout + done.stderr
    assert "forked" in done.stdout and "after step 2" in done.stdout, out
    (new,) = set((where / ".tether").glob("run_*.jsonl")) - {recorded}
    after = events(new)
    # By reference, with no mode, and its first event after run.created is
    # the marker.
    assert "mode" not in after[0]["data"]["parent"]
    assert after[1]["data"]["reason"] == "forked"
    # A command with no --rerun is refused, and starts nothing.
    refused = run(where, "tether", "fork", str(recorded), "--at", "2", "--", "touch", "started")
    assert refused.returncode == 2 and "add --rerun" in refused.stderr
    assert not (where / "started").exists()


# An `[[agent]]` table for the example: what `tether launch notes` starts.
TABLE = f"""
[[agent]]
name = "notes"
command = {json.dumps(sys.executable)}
args = ["agent.py", "--pace", "0"]
provider = "fake"
script = "script.json"
reports_tools = true
steerable = true
"""


def test_a_launched_run_is_forked_with_no_command_and_one_that_was_not_wants_it(where):
    where, by_hand = where
    with (where / "tether.toml").open("a") as config:
        config.write(TABLE)
    launched = run(where, "tether", "launch", "notes", "--task", "the release notes")
    assert launched.returncode == 0, launched.stdout + launched.stderr
    (parent,) = set((where / ".tether").glob("run_*.jsonl")) - {by_hand}
    for _ in range(400):
        if events(parent)[-1]["data"].get("state") == "halted":
            break
        time.sleep(0.05)
    else:
        pytest.fail(f"the launched run never halted: {parent.with_suffix('.log').read_text()}")
    before = set((where / ".tether").glob("run_*.jsonl"))

    def fork(of: Path, *flags: str):
        return run(where, "tether", "fork", str(of), "--at", "2", "--rerun", "--note", NOTE, *flags)

    # Another task than the one it was launched with is refused, and a run
    # nothing launched has no table: its command is to be given.
    wrong = fork(parent, "--task", "something else")
    assert wrong.returncode == 2 and "is not the one" in wrong.stderr, wrong.stderr
    own = fork(by_hand)
    assert own.returncode == 2 and "give its command after --" in own.stderr, own.stderr
    assert set((where / ".tether").glob("run_*.jsonl")) == before

    done = fork(parent, "--task", "the release notes")

    out = done.stdout + done.stderr
    # Forked, whether the live half then finishes or halts on its budget.
    assert done.returncode in (0, 1), out
    assert "with [[agent]] notes started again" in out
    assert "steps 1 to 2 were answered from the recording at no cost (2 model requests)" in out
    assert "recorded at the fork point and read" in out
    (new,) = set((where / ".tether").glob("run_*.jsonl")) - before
    # The daemon started the table's command, and at step 3 it had the note.
    log = new.with_suffix(".log").read_text()
    assert f"step 3: read a note from operator: {NOTE}" in log, log
    after = events(new)
    created = after[0]["data"]
    assert created["parent"]["mode"] == "rerun" and created["parent"]["step"] == 2
    assert created["parent"]["run_id"] == events(parent)[0]["run"]
    # Its own launch, with the hash of the task it was given, put to its
    # policy before the program was started.
    assert created["launched_from"] == events(parent)[0]["data"]["launched_from"]
    assert (after[2]["type"], after[2]["data"]["name"]) == ("tool.call", "launch")
    assert marker(after)["step"] == 2
