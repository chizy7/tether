"""`tether rerun` with a real program: examples/raw-loop-py, started again and
answered from a recording of itself. The scripted model, so no API key."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parents[3]
EXAMPLE = REPO / "examples" / "raw-loop-py"

# The one line of the agent a test changes: from its third request on, it
# asks for something more.
LINE = "        messages.append(tether.tool_results(results))\n"
CHANGED = LINE + (
    "        if len(messages) >= 6:\n"
    '            messages.append(tether.user("Say it in French."))\n'
)

# What stands in for the provider once a rerun is live.
REST = {"replies": [[{"type": "text", "text": "Dit en direct."}]], "usd_per_call": 0.25}


def binary(name: str) -> Path:
    path = REPO / "target" / "debug" / name
    if not path.exists():
        pytest.fail(f"{path} is not built; run `cargo build -p tether-cli -p tetherd` first")
    return path


@pytest.fixture
def where(monkeypatch):
    """A short-lived copy of the example, with `tether` on PATH and this
    checkout's SDK for the programs started. Short path: sockets have a
    length limit."""
    tether = binary("tether")
    monkeypatch.setenv("TETHERD", str(binary("tetherd")))
    monkeypatch.setenv("PATH", f"{tether.parent}{os.pathsep}{os.environ['PATH']}")
    monkeypatch.setenv("PYTHONPATH", str(REPO / "sdks" / "python" / "src"))
    # A daemon that leaves soon after its last run.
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
    with tempfile.TemporaryDirectory(prefix="trr") as tmp:
        tmp = Path(tmp).resolve()
        for name in ("agent.py", "script.json", "tether.toml"):
            shutil.copy(EXAMPLE / name, tmp / name)
        agent = (tmp / "agent.py").read_text()
        assert LINE in agent, "the example's loop has changed; so must this test"
        (tmp / "changed.py").write_text(agent.replace(LINE, CHANGED))
        (tmp / "rest.json").write_text(json.dumps(REST))
        yield tmp
        if pkill:
            subprocess.run([pkill, "-f", str(tmp / ".tether" / "tetherd.sock")], check=False)


def run(where: Path, *args: str) -> subprocess.CompletedProcess:
    return subprocess.run(args, cwd=where, capture_output=True, text=True, timeout=120)


def events(trace: Path) -> list:
    return [json.loads(line) for line in trace.read_text().splitlines()]


def record(where: Path, *args: str) -> Path:
    """Run the example once and return its trace."""
    done = run(where, sys.executable, "agent.py", *args)
    assert done.returncode == 0, done.stdout + done.stderr
    (trace,) = (where / ".tether").glob("run_*.jsonl")
    return trace


def rerun(where: Path, recorded: Path, *args: str, program: str = "agent.py", flags=()):
    """`tether rerun` of `recorded` with the example as its program. Returns
    the finished process and the new trace."""
    before = set((where / ".tether").glob("run_*.jsonl"))
    done = run(
        where,
        "tether",
        "rerun",
        str(recorded),
        *flags,
        "--",
        sys.executable,
        program,
        *args,
    )
    new = set((where / ".tether").glob("run_*.jsonl")) - before
    return done, (new.pop() if new else None)


def asked(trace: list) -> list:
    """What a run asked for, in order."""
    out = []
    for event in trace:
        if event["type"] == "model.request":
            out.append(("model", event["data"]["messages"]))
        elif event["type"] == "tool.call":
            out.append(("tool", event["data"]["name"], event["data"]["arguments"]))
    return out


def of(trace: list, kind: str) -> list:
    return [event for event in trace if event["type"] == kind]


def test_the_unchanged_program_is_answered_from_the_recording(where):
    recorded = record(where)

    done, new = rerun(where, recorded)

    assert done.returncode == 0, done.stdout + done.stderr
    assert "Wrote hello.txt and read it back." in done.stdout
    assert "every request was answered from the recording, at no cost" in done.stdout
    before, after = events(recorded), events(new)
    # The same model requests and tool calls, in the same order.
    assert asked(before) == asked(after)
    assert len(of(after, "model.request")) == 3
    # Every response is the recorded one again: the same message, usage and
    # latency, at the recorded time, and each tick has the recorded price.
    for old, new_event in zip(
        of(before, "model.response") + of(before, "budget.tick"),
        of(after, "model.response") + of(after, "budget.tick"),
    ):
        assert (old["data"], old["ts"]) == (new_event["data"], new_event["ts"])
    # Nothing ran live: no tool, so the workspace it would run in is empty.
    assert list(new.with_suffix(".workspace").iterdir()) == []
    assert after[-1]["data"]["budget"] == before[-1]["data"]["budget"]
    # The trace names its recording and carries none of it.
    assert after[0]["data"]["parent"] == {
        "run_id": before[0]["run"],
        "step": 3,
        "seq": before[-1]["seq"],
        "hash": before[-1]["hash"],
        "mode": "rerun",
    }
    assert run(where, "tether", "verify", str(new)).returncode == 0
    diff = run(where, "tether", "diff", str(recorded), str(new))
    assert diff.returncode == 0, diff.stdout
    assert "no divergence" in diff.stdout


def test_a_changed_third_request_stops_the_run_and_exits_2(where):
    recorded = record(where)

    done, new = rerun(where, recorded, program="changed.py")

    why = "model request 3 has no recorded response: message 7 of 7 differs from the recording"
    assert done.returncode == 2, done.stdout + done.stderr
    assert f"left the recording and stopped: {why}" in done.stdout
    assert "2 of 3 model requests answered from the recording at no cost" in done.stdout
    after = events(new)
    # Halted as diverged, on the request that differs: it is in the trace
    # with its decision, and the halt is the event after.
    assert after[-1]["type"] == "run.state"
    assert after[-1]["data"] == {"state": "halted", "reason": f"diverged: {why}"}
    assert [event["type"] for event in after[-3:-1]] == ["model.request", "policy.decision"]
    assert after[-3]["step"] == 3 and after[-1]["seq"] == after[-3]["seq"] + 2
    assert len(after[-3]["data"]["messages"]) == 7
    # Two responses, both the recording's, and nothing spent beyond them.
    assert len(of(after, "model.response")) == 2
    assert of(after, "budget.tick")[-1]["data"] == of(events(recorded), "budget.tick")[3]["data"]


def test_with_live_after_divergence_the_changed_program_finishes_live(where):
    recorded = record(where)

    flags = ("--live-after-divergence", "--script", "rest.json")
    done, new = rerun(where, recorded, program="changed.py", flags=flags)

    assert done.returncode == 0, done.stdout + done.stderr
    assert "Dit en direct." in done.stdout
    assert "2 of 3 model requests answered from the recording at no cost, 1 live" in done.stdout
    assert "left the recording and carried on live: model request 3" in done.stdout
    after = events(new)
    assert after[-1]["type"] == "run.finished"
    assert after[-1]["data"]["outcome"] == "Dit en direct."
    # The live request is the only one that cost anything.
    assert after[-1]["data"]["budget"]["usd_used"] == 0.25


def test_a_model_only_recording_is_refused_before_the_program_starts(where):
    # Recorded through the endpoint with no tool hook: a model-only run,
    # whose program ran whatever tools it had itself.
    recording = run(
        where,
        "tether",
        "run",
        "--endpoint",
        "--script",
        "script.json",
        "--",
        sys.executable,
        "-c",
        "pass",
    )
    assert recording.returncode == 0, recording.stdout + recording.stderr
    (recorded,) = (where / ".tether").glob("run_*.jsonl")
    assert events(recorded)[0]["data"]["model_only"] is True

    done = run(
        where,
        "tether",
        "rerun",
        str(recorded),
        "--",
        sys.executable,
        "-c",
        "open('started', 'w')",
    )

    assert done.returncode == 1, done.stdout + done.stderr
    assert "this run cannot be rerun: the run was model-only" in done.stderr
    # Refused before anything started: no program, and no second trace.
    assert not (where / "started").exists()
    assert len(list((where / ".tether").glob("run_*.jsonl"))) == 1


def test_the_program_gets_the_recorded_note_at_the_same_request(where):
    recorded = record(where, "--steer", "Keep the greeting short.")

    # No `--steer` this time: nobody posts a note. The one in the recording
    # is the run's to bring back.
    done, new = rerun(where, recorded)

    assert done.returncode == 0, done.stdout + done.stderr
    assert "note from operator: Keep the greeting short." in done.stdout
    assert "every request was answered from the recording" in done.stdout
    before, after = events(recorded), events(new)
    (old_note,), (new_note,) = of(before, "steer.note"), of(after, "steer.note")
    assert old_note["data"] == new_note["data"]
    (old_read,), (new_read,) = of(before, "steer.read"), of(after, "steer.read")
    # Read at the same place: before the first request, which holds it.
    assert (old_read["seq"], old_read["step"]) == (new_read["seq"], new_read["step"])
    assert asked(before) == asked(after)
