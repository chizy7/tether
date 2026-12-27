"""The SDK against a real daemon, with the scripted model. No API key."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

import grpc
import pytest
import tether

REPO = Path(__file__).resolve().parents[3]

SCRIPT = {
    "replies": [
        [
            {
                "type": "tool_use",
                "id": "call_1",
                "name": "write_file",
                "arguments": {"path": "notes.txt", "content": "from python\n"},
            }
        ],
        [
            {
                "type": "tool_use",
                "id": "call_2",
                "name": "exec",
                "arguments": {"argv": ["rm", "notes.txt"]},
            }
        ],
        [{"type": "text", "text": "Done."}],
    ]
}

POLICY = """
[[rule]]
name = "writes"
match = { tool = "sandbox.write_file" }
action = "allow"

[[rule]]
name = "no-rm"
match = { tool = "sandbox.exec", argv0 = "rm" }
action = "%s"
"""


def tetherd() -> str:
    path = os.environ.get("TETHERD") or str(REPO / "target" / "debug" / "tetherd")
    if not Path(path).exists():
        pytest.fail(f"{path} is not built; run `cargo build -p tetherd` first")
    return path


@pytest.fixture
def where(monkeypatch):
    """A short-lived directory with a script and a policy, and the daemon
    binary named for the SDK to start. Short path: sockets have a length limit."""
    monkeypatch.setenv("TETHERD", tetherd())
    # Found now: one test empties PATH, and teardown runs before it is restored.
    pkill = shutil.which("pkill")
    for name in ("TETHER_SOCKET", "TETHER_DIR", "TETHER_POLICY"):
        monkeypatch.delenv(name, raising=False)
    with tempfile.TemporaryDirectory(prefix="tsdk") as tmp:
        tmp = Path(tmp)
        (tmp / "script.json").write_text(json.dumps(SCRIPT))
        (tmp / "deny.toml").write_text(POLICY % "deny")
        (tmp / "ask.toml").write_text(POLICY % "ask")
        yield tmp
        # Stop the daemon this test started rather than wait out its idle time.
        if pkill:
            subprocess.run([pkill, "-f", str(tmp / "runs" / "tetherd.sock")], check=False)


def start(where: Path, policy: str = "deny.toml", **kwargs) -> tether.Run:
    return tether.Run(
        policy=where / policy,
        provider="fake",
        script=where / "script.json",
        dir=where / "runs",
        **kwargs,
    )


def trace(run: tether.Run) -> list:
    return [json.loads(line) for line in Path(run.trace_path).read_text().splitlines()]


def test_an_agent_loop_runs_to_the_end(where):
    with start(where) as run:
        assert [tool.name for tool in run.tools] == ["exec", "read_file", "write_file", "list_dir"]
        assert run.tools[0].input_schema["required"] == ["argv"]

        messages = [tether.system("Be brief."), tether.user("Tidy up.")]
        said = None
        while said is None:
            reply = run.complete(model="fake-1", messages=messages)
            messages.append(reply.message)
            if not reply.tool_calls:
                said = reply.text
                break
            results = [run.call_tool(call) for call in reply.tool_calls]
            messages.append(tether.tool_results(results))
        run.finish(said)

    assert said == "Done."
    events = trace(run)
    assert events[0]["type"] == "run.created"
    assert events[-1]["type"] == "run.finished"
    assert events[-1]["data"]["outcome"] == "Done."

    # The write really happened, in the run's own workspace.
    workspace = Path(run.trace_path).with_suffix(".workspace")
    assert (workspace / "notes.txt").read_text() == "from python\n"

    # The denied `rm` came back as a failed result, not an exception.
    results = [e["data"] for e in events if e["type"] == "tool.result"]
    assert [r["is_error"] for r in results] == [False, True]
    decisions = [e["data"] for e in events if e["type"] == "policy.decision" and e["data"]["rule"]]
    assert [d["rule"] for d in decisions] == ["writes", "no-rm"]


def test_reply_and_tool_result_carry_what_the_daemon_sent(where):
    with start(where) as run:
        reply = run.complete(model="fake-1", messages=[tether.user("Tidy up.")])
        assert reply.message["role"] == "assistant"
        assert reply.text == ""
        assert reply.stop_reason is None
        (call,) = reply.tool_calls
        assert (call.id, call.name) == ("call_1", "write_file")
        assert call.arguments == {"path": "notes.txt", "content": "from python\n"}

        result = run.call_tool(call)
        assert (result.id, result.is_error, result.content) == ("call_1", False, {"bytes": 12})
        assert result.block() == {
            "type": "tool_result",
            "id": "call_1",
            "content": {"bytes": 12},
            "is_error": False,
        }


def test_leaving_the_block_finishes_the_run_and_raising_halts_it(where):
    with start(where) as finished:
        finished.complete(model="fake-1", messages=[tether.user("Tidy up.")])
    assert trace(finished)[-1]["type"] == "run.finished"

    with pytest.raises(ValueError):
        with start(where) as halted:
            halted.complete(model="fake-1", messages=[tether.user("Tidy up.")])
            raise ValueError("the agent broke")
    last = trace(halted)[-1]
    assert (last["type"], last["data"]["state"]) == ("run.state", "halted")
    assert last["data"]["reason"] == "kill switch: halt requested"


def test_a_halted_run_raises_halted(where):
    run = start(where)
    run.halt()
    with pytest.raises(tether.Halted) as error:
        run.complete(model="fake-1", messages=[tether.user("More.")])
    assert error.value.code == grpc.StatusCode.FAILED_PRECONDITION
    with pytest.raises(tether.Halted):
        run.call_tool(tether.ToolCall("x", "exec", {"argv": ["ls"]}))
    run.close()


def test_an_ask_is_answered_from_another_thread(where):
    with start(where, policy="ask.toml") as run:
        run.complete(model="fake-1", messages=[tether.user("Tidy up.")])
        outcome = {}

        def call():
            outcome["result"] = run.call_tool(
                tether.ToolCall("c", "exec", {"argv": ["rm", "-rf", "."]})
            )

        waiting = threading.Thread(target=call)
        waiting.start()
        # The events stream shows the ask; answer it.
        for event in run.events():
            if event.type == "policy.ask":
                assert "rm" in event.data["data"]["prompt"]
                run.answer(event.data["data"]["subject"], allow=False)
                break
        waiting.join(timeout=10)
        assert not waiting.is_alive()
        assert outcome["result"].is_error
        # The daemon says who answered: the holder of the answer token.
        assert outcome["result"].content == "denied by operator"


def test_an_approver_answers_with_the_answer_token_and_nothing_else_does(where):
    with start(where, policy="ask.toml") as run:
        run.complete(model="fake-1", messages=[tether.user("Tidy up.")])
        outcome = {}

        def call():
            outcome["result"] = run.call_tool(
                tether.ToolCall("c", "exec", {"argv": ["rm", "-rf", "."]})
            )

        waiting = threading.Thread(target=call)
        waiting.start()
        for event in run.events():
            if event.type == "policy.ask":
                subject = event.data["data"]["subject"]
                break
        # Something that knows the run's id and no secret of it is refused.
        with pytest.raises(tether.TetherError) as error:
            tether.answer(run.id, "tether-" + "0" * 32, subject, True, dir=where / "runs")
        assert error.value.code == grpc.StatusCode.UNAUTHENTICATED
        # So is the run's own token: making calls is not approving them.
        with pytest.raises(tether.TetherError) as error:
            tether.answer(run.id, run._auth[0][1], subject, True, dir=where / "runs")
        assert error.value.code == grpc.StatusCode.UNAUTHENTICATED
        assert waiting.is_alive()
        # An approver does not start a daemon to ask about a run it is not in.
        with pytest.raises(tether.TetherError) as error:
            tether.answer(run.id, run.answer_token, subject, True, dir=where / "elsewhere")
        assert error.value.code == grpc.StatusCode.UNAVAILABLE
        assert not (where / "elsewhere").exists()
        # The approver is given the answer token, and that is enough.
        tether.answer(run.id, run.answer_token, subject, True, dir=where / "runs")
        waiting.join(timeout=10)
        assert not waiting.is_alive()
        # The call went ahead: what came back is the command's own result.
        assert "exit_code" in outcome["result"].content
    answers = [event for event in trace(run) if event["type"] == "policy.answer"]
    assert [answer["data"]["answered_by"] for answer in answers] == ["operator"]


def test_a_call_without_the_runs_token_is_refused(where):
    with start(where) as run:
        held, run._auth = run._auth, ()
        with pytest.raises(tether.TetherError) as error:
            run.complete(model="fake-1", messages=[tether.user("Tidy up.")])
        assert error.value.code == grpc.StatusCode.UNAUTHENTICATED
        assert "token" in str(error.value)
        run._auth = (("x-tether-run", "tether-" + "0" * 32),)
        with pytest.raises(tether.TetherError):
            run.finish()
        # The run is untouched, and its creator can still end it.
        assert [event["type"] for event in trace(run)] == ["run.created", "run.state"]
        run._auth, run._over = held, False
    assert trace(run)[-1]["type"] == "run.finished"


def test_events_streams_the_whole_trace_of_a_finished_run(where):
    with start(where) as run:
        run.complete(model="fake-1", messages=[tether.user("Tidy up.")])
        run.finish("early")
        seen = list(run.events())
    assert [event.seq for event in seen] == list(range(len(seen)))
    assert [event.data for event in seen] == trace(run)


def test_refused_requests_raise_with_the_status(where):
    with pytest.raises(tether.TetherError) as error:
        tether.Run(
            policy=where / "missing.toml",
            provider="fake",
            script=where / "script.json",
            dir=where / "runs",
        )
    assert error.value.code == grpc.StatusCode.INVALID_ARGUMENT
    assert not isinstance(error.value, tether.Halted)

    with pytest.raises(tether.TetherError) as error:
        tether.Run(policy=where / "deny.toml", provider="llama", dir=where / "runs")
    assert error.value.code == grpc.StatusCode.UNIMPLEMENTED

    with start(where) as run:
        with pytest.raises(tether.TetherError) as error:
            run.complete(model="fake-1", messages=[tether.user("hi")], tools=["teleport"])
        assert error.value.code == grpc.StatusCode.INVALID_ARGUMENT


def test_environment_fills_in_what_was_not_passed(where, monkeypatch):
    # What `tether run -- <command>` sets for the agent it starts.
    monkeypatch.setenv("TETHER_DIR", str(where / "runs"))
    monkeypatch.setenv("TETHER_POLICY", str(where / "deny.toml"))
    with tether.Run(provider="fake", script=where / "script.json") as run:
        pass
    assert Path(run.trace_path).parent == (where / "runs").resolve()
    assert trace(run)[0]["data"]["policy"] == (where / "deny.toml").read_text()


def test_long_socket_path_is_refused_before_starting_the_daemon(where):
    limit = 107 if sys.platform == "linux" else 103
    socket = where.resolve() / ("界" * 36)
    with pytest.raises(tether.TetherError) as error:
        start(where, socket=socket)
    message = str(error.value)
    assert error.value.code == grpc.StatusCode.UNAVAILABLE
    assert str(socket) in message
    assert f"{len(os.fsencode(socket))} bytes" in message
    assert f"allows {limit}" in message
    assert "TETHER_SOCKET" in message
    assert not (where / "tetherd.log").exists()


def test_long_socket_path_in_the_private_bind_directory(where, monkeypatch):
    # The final name fits, but the daemon first binds at .<8 hex digits>/s.
    limit = 107 if sys.platform == "linux" else 103
    base = where.resolve()
    padding = limit - len(os.fsencode(base / ".00000000/s"))
    parent = base / ("x" * padding)
    monkeypatch.setenv("TETHER_SOCKET", str(parent / "s"))
    with pytest.raises(tether.TetherError, match=f"{limit + 1} bytes"):
        start(where)
    assert not parent.exists()


def test_no_daemon_and_no_binary_is_a_clear_error(where, monkeypatch):
    monkeypatch.delenv("TETHERD")
    monkeypatch.setenv("PATH", "/nonexistent")
    with pytest.raises(tether.TetherError) as error:
        start(where)
    assert "neither tetherd nor tether is on PATH" in str(error.value)


def post(where: Path, run: tether.Run, text: str):
    """Post a note as the operator does: with the credential the daemon
    left beside its socket, which the agent is not given."""
    from tether import _run

    token = (where / "runs" / "operator.token").read_text().strip()
    channel = _run._connect(where / "runs" / "tetherd.sock", start=False)
    try:
        request = _run.pb.SteerRequest(run_id=run.id, text=text)
        stub = _run.pb_grpc.TetherStub(channel)
        return stub.Steer(request, metadata=(("x-tether-operator", token),))
    finally:
        channel.close()


def test_steer_returns_the_notes_posted_since_the_last_call_and_each_once(where):
    with start(where, steerable=True) as run:
        run.complete(model="fake-1", messages=[tether.user("Tidy up.")])
        # Asking with nothing posted is fine, and leaves nothing in the trace.
        assert run.steer() == []
        first = post(where, run, "skip the migration")
        second = post(where, run, "use the staging key")
        notes = run.steer()
        assert notes == [
            tether.Note(first.id, "skip the migration", "operator"),
            tether.Note(second.id, "use the staging key", "operator"),
        ]
        assert run.steer() == []
    events = trace(run)
    assert events[0]["data"]["steerable"] is True
    assert [e["data"]["text"] for e in events if e["type"] == "steer.note"] == [
        "skip the migration",
        "use the staging key",
    ]
    readings = [e["data"] for e in events if e["type"] == "steer.read"]
    assert readings == [{"ids": [first.id, second.id]}]


def test_a_run_not_created_steerable_takes_no_notes(where):
    with start(where) as run:
        run.complete(model="fake-1", messages=[tether.user("Tidy up.")])
        with pytest.raises(grpc.RpcError) as error:
            post(where, run, "hello")
        assert error.value.code() == grpc.StatusCode.FAILED_PRECONDITION
        with pytest.raises(tether.TetherError) as error:
            run.steer()
        assert error.value.code == grpc.StatusCode.FAILED_PRECONDITION
    events = trace(run)
    assert "steerable" not in events[0]["data"]
    assert not [e for e in events if e["data"].get("server") == "tether"]


LAUNCHED = """
import os, sys
import tether

with tether.Run(policy="ignored.toml", provider="anthropic") as run:
    assert run.answer_token == "", "a launched program answers none of its own asks"
    assert "TETHER_ATTACH" not in os.environ
    run.complete(model="fake-1", messages=[tether.user("Go.")])
    written = {"path": "task.txt", "content": os.environ["TETHER_TASK"]}
    wrote = run.call_tool(tether.ToolCall("w1", "write_file", written))
    assert not wrote.is_error, wrote
    run.finish(sys.argv[1:])
"""


def test_a_launched_program_takes_the_run_it_was_launched_for(where, monkeypatch):
    """`Run()` in a program the daemon launched is the launched run, and
    not a second one: the SDK finds it in `TETHER_ATTACH`."""
    import time

    from tether import _run

    # The program runs beside its file and inherits the daemon's
    # environment: it finds this SDK by an absolute path.
    monkeypatch.setenv("PYTHONPATH", str(Path(tether.__file__).resolve().parents[1]))

    (where / "agent.py").write_text(LAUNCHED)
    (where / "script.json").write_text(
        json.dumps({"replies": [[{"type": "text", "text": "On it."}]]})
    )
    (where / "tether.toml").write_text(
        (POLICY % "deny")
        + '\n[[agent]]\nname = "scribe"\n'
        + f"command = {json.dumps(sys.executable)}\n"
        + 'args = ["agent.py", "--careful", "two words"]\n'
        + 'provider = "fake"\nscript = "script.json"\nreports_tools = true\n'
    )
    # A task a shell would act on, if one ever read it: all it could do is
    # make an empty `marked` file.
    task = "write this down; $(touch marked) `touch marked`"
    socket = where / "runs" / "tetherd.sock"
    channel = _run._connect(socket)
    try:
        token = (where / "runs" / "operator.token").read_text().strip()
        result = _run.pb_grpc.TetherStub(channel).Launch(
            _run.pb.LaunchRequest(
                config_path=str(where / "tether.toml"),
                name="scribe",
                task=task,
                dir=str(where / "runs"),
            ),
            metadata=(("x-tether-operator", token),),
        )
    finally:
        channel.close()
    assert result.launched, result

    path = Path(result.run.trace_path)
    for _ in range(400):
        events = [json.loads(line) for line in path.read_text().splitlines()]
        if events[-1]["type"] == "run.finished":
            break
        time.sleep(0.025)
    else:
        pytest.fail(f"never finished: {path.with_suffix('.log').read_text()}")
    said = path.with_suffix(".log").read_text()

    # One run, the launched one, with the program's calls in it.
    assert [p.name for p in (where / "runs").glob("*.jsonl")] == [path.name]
    created = events[0]["data"]
    assert created["launched_from"]["agent"] == "scribe"
    assert created["launched_from"]["by"] == "operator"
    assert "write this down" not in json.dumps(events[0])
    assert created["model"]["provider"] == "fake"
    calls = [e["data"] for e in events if e["type"] == "tool.call"]
    assert [(c["server"], c["name"]) for c in calls] == [
        ("tether", "launch"),
        ("sandbox", "write_file"),
    ], said
    assert calls[1]["arguments"]["content"] == task
    assert (path.with_suffix(".workspace") / "task.txt").read_text() == task
    # The program's arguments are the file's, and it finished its own run.
    assert events[-1]["data"]["outcome"] == ["--careful", "two words"]
    assert not (where / "marked").exists()
