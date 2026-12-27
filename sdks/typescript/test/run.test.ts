// The SDK against a real daemon, with the scripted model. No API key.

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { afterEach, beforeEach, test } from "node:test";

import * as grpc from "@grpc/grpc-js";
import { status } from "@grpc/grpc-js";
import * as protoLoader from "@grpc/proto-loader";

import * as tether from "../src/index";

// From dist/test, the repository root is four levels up.
const REPO = path.resolve(__dirname, "..", "..", "..", "..");

const SCRIPT = {
  replies: [
    [
      {
        type: "tool_use",
        id: "call_1",
        name: "write_file",
        arguments: { path: "notes.txt", content: "from typescript\n" },
      },
    ],
    [{ type: "tool_use", id: "call_2", name: "exec", arguments: { argv: ["rm", "notes.txt"] } }],
    [{ type: "text", text: "Done." }],
  ],
};

const policy = (action: string) => `
[[rule]]
name = "writes"
match = { tool = "sandbox.write_file" }
action = "allow"

[[rule]]
name = "no-rm"
match = { tool = "sandbox.exec", argv0 = "rm" }
action = "${action}"
`;

/** A short-lived directory with a script and two policies. Short path: sockets have a length limit. */
let where = "";
const saved: Record<string, string | undefined> = {};
const VARIABLES = ["TETHERD", "TETHER_SOCKET", "TETHER_DIR", "TETHER_POLICY", "PATH"];

beforeEach(() => {
  for (const name of VARIABLES) saved[name] = process.env[name];
  const daemon = process.env.TETHERD || path.join(REPO, "target", "debug", "tetherd");
  assert.ok(fs.existsSync(daemon), `${daemon} is not built; run \`cargo build -p tetherd\` first`);
  process.env.TETHERD = daemon;
  for (const name of ["TETHER_SOCKET", "TETHER_DIR", "TETHER_POLICY"]) delete process.env[name];

  where = fs.mkdtempSync(path.join(os.tmpdir(), "tsdk"));
  fs.writeFileSync(path.join(where, "script.json"), JSON.stringify(SCRIPT));
  fs.writeFileSync(path.join(where, "deny.toml"), policy("deny"));
  fs.writeFileSync(path.join(where, "ask.toml"), policy("ask"));
});

afterEach(() => {
  for (const name of VARIABLES) {
    if (saved[name] === undefined) delete process.env[name];
    else process.env[name] = saved[name];
  }
  // Stop the daemon this test started rather than wait out its idle time.
  spawnSync("pkill", ["-f", path.join(where, "runs", "tetherd.sock")]);
  fs.rmSync(where, { recursive: true, force: true });
});

function options(extra: tether.RunOptions = {}): tether.RunOptions {
  return {
    policy: path.join(where, "deny.toml"),
    provider: "fake",
    script: path.join(where, "script.json"),
    dir: path.join(where, "runs"),
    ...extra,
  };
}

function trace(run: tether.Run): any[] {
  return fs
    .readFileSync(run.tracePath, "utf8")
    .split("\n")
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

async function refused(doing: Promise<unknown>): Promise<tether.TetherError> {
  try {
    await doing;
  } catch (error) {
    assert.ok(error instanceof tether.TetherError, `not a TetherError: ${error}`);
    return error;
  }
  assert.fail("the call was not refused");
}

test("an agent loop runs to the end", async () => {
  let said: string | undefined;
  const run = await tether.withRun(options(), async (run) => {
    assert.deepEqual(
      run.tools.map((tool) => tool.name),
      ["exec", "read_file", "write_file", "list_dir"],
    );
    const schema = run.tools[0]?.inputSchema as { required: string[] } | undefined;
    assert.deepEqual(schema?.required, ["argv"]);

    const messages = [tether.system("Be brief."), tether.user("Tidy up.")];
    for (;;) {
      const reply = await run.complete({ model: "fake-1", messages });
      messages.push(reply.message);
      if (reply.toolCalls.length === 0) {
        said = reply.text;
        break;
      }
      const results = [];
      for (const call of reply.toolCalls) results.push(await run.callTool(call));
      messages.push(tether.toolResults(results));
    }
    await run.finish(said);
    return run;
  });

  assert.equal(said, "Done.");
  const events = trace(run);
  assert.equal(events[0].type, "run.created");
  assert.equal(events.at(-1).type, "run.finished");
  assert.equal(events.at(-1).data.outcome, "Done.");

  // The write really happened, in the run's own workspace.
  const workspace = run.tracePath.replace(/\.jsonl$/, ".workspace");
  assert.equal(fs.readFileSync(path.join(workspace, "notes.txt"), "utf8"), "from typescript\n");

  // The denied `rm` came back as a failed result, not an exception.
  const results = events.filter((e) => e.type === "tool.result").map((e) => e.data);
  assert.deepEqual(
    results.map((r) => r.is_error),
    [false, true],
  );
  const rules = events
    .filter((e) => e.type === "policy.decision" && e.data.rule)
    .map((e) => e.data.rule);
  assert.deepEqual(rules, ["writes", "no-rm"]);
});

test("a reply and a tool result carry what the daemon sent", async () => {
  await tether.withRun(options(), async (run) => {
    const reply = await run.complete({ model: "fake-1", messages: [tether.user("Tidy up.")] });
    assert.equal(reply.message.role, "assistant");
    assert.equal(reply.text, "");
    assert.equal(reply.stopReason, null);
    assert.equal(reply.inputTokens, 0);
    assert.deepEqual(reply.toolCalls, [
      {
        id: "call_1",
        name: "write_file",
        arguments: { path: "notes.txt", content: "from typescript\n" },
      },
    ]);

    const result = await run.callTool(reply.toolCalls[0]!);
    assert.deepEqual(
      { id: result.id, isError: result.isError, content: result.content },
      { id: "call_1", isError: false, content: { bytes: 16 } },
    );
    assert.equal(typeof result.durationMs, "number");
    assert.deepEqual(tether.toolResults([result]), {
      role: "tool",
      content: [{ type: "tool_result", id: "call_1", content: { bytes: 16 }, is_error: false }],
    });
  });
});

test("withRun finishes the run when the body returns and halts it when the body throws", async () => {
  const finished = await tether.withRun(options(), async (run) => {
    await run.complete({ model: "fake-1", messages: [tether.user("Tidy up.")] });
    return run;
  });
  assert.equal(trace(finished).at(-1).type, "run.finished");

  let halted: tether.Run | undefined;
  await assert.rejects(
    tether.withRun(options(), async (run) => {
      halted = run;
      await run.complete({ model: "fake-1", messages: [tether.user("Tidy up.")] });
      throw new RangeError("the agent broke");
    }),
    RangeError,
  );
  const last = trace(halted!).at(-1);
  assert.deepEqual([last.type, last.data.state], ["run.state", "halted"]);
  assert.equal(last.data.reason, "kill switch: halt requested");
});

test("a halted run throws Halted", async () => {
  const run = await tether.Run.start(options());
  await run.halt();
  const error = await refused(run.complete({ model: "fake-1", messages: [tether.user("More.")] }));
  assert.ok(error instanceof tether.Halted);
  assert.equal(error.code, status.FAILED_PRECONDITION);
  const again = await refused(run.callTool({ id: "x", name: "exec", arguments: { argv: ["ls"] } }));
  assert.ok(again instanceof tether.Halted);
  run.close();
});

test("an ask is answered while the call that asked is waiting", async () => {
  await tether.withRun(options({ policy: path.join(where, "ask.toml") }), async (run) => {
    await run.complete({ model: "fake-1", messages: [tether.user("Tidy up.")] });
    // Not awaited yet: it waits for the answer.
    const waiting = run.callTool({
      id: "c",
      name: "exec",
      arguments: { argv: ["rm", "-rf", "."] },
    });
    // The events stream shows the ask; answer it.
    for await (const event of run.events()) {
      if (event.type === "policy.ask") {
        assert.match(event.data.data.prompt, /rm/);
        await run.answer(event.data.data.subject, false);
        break;
      }
    }
    const result = await waiting;
    assert.equal(result.isError, true);
    // The daemon says who answered: the holder of the answer token.
    assert.equal(result.content, "denied by operator");
  });
});

test("an approver answers with the answer token, and nothing else does", async () => {
  const dir = path.join(where, "runs");
  let seen: tether.Run | undefined;
  await tether.withRun(options({ policy: path.join(where, "ask.toml") }), async (run) => {
    seen = run;
    await run.complete({ model: "fake-1", messages: [tether.user("Tidy up.")] });
    const waiting = run.callTool({
      id: "c",
      name: "exec",
      arguments: { argv: ["rm", "-rf", "."] },
    });
    let subjectSeq = -1;
    for await (const event of run.events()) {
      if (event.type === "policy.ask") {
        subjectSeq = event.data.data.subject;
        break;
      }
    }
    // Something that knows the run's id and no secret of it is refused.
    const ask = { runId: run.id, subjectSeq, allow: true, dir };
    const stranger = await refused(
      tether.answer({ ...ask, answerToken: `tether-${"0".repeat(32)}` }),
    );
    assert.equal(stranger.code, status.UNAUTHENTICATED);
    // An approver does not start a daemon to ask about a run it is not in.
    const elsewhere = path.join(where, "elsewhere");
    const nobody = await refused(
      tether.answer({ ...ask, answerToken: run.answerToken, dir: elsewhere }),
    );
    assert.equal(nobody.code, status.UNAVAILABLE);
    assert.equal(fs.existsSync(elsewhere), false);
    // The approver is given the answer token, and that is enough.
    await tether.answer({ ...ask, answerToken: run.answerToken });
    // The call went ahead: what came back is the command's own result.
    const result = await waiting;
    assert.ok("exit_code" in (result.content as object));
  });
  assert.ok(seen);
  const answers = trace(seen).filter((event) => event.type === "policy.answer");
  assert.deepEqual(
    answers.map((event) => event.data.answered_by),
    ["operator"],
  );
});

test("events streams the whole trace of a finished run", async () => {
  await tether.withRun(options(), async (run) => {
    await run.complete({ model: "fake-1", messages: [tether.user("Tidy up.")] });
    await run.finish("early");
    const seen = [];
    for await (const event of run.events()) seen.push(event);
    assert.deepEqual(
      seen.map((event) => event.seq),
      seen.map((_, at) => at),
    );
    assert.deepEqual(
      seen.map((event) => event.data),
      trace(run),
    );
  });
});

test("refused requests throw with the status", async () => {
  const missing = await refused(
    tether.Run.start(options({ policy: path.join(where, "missing.toml") })),
  );
  assert.equal(missing.code, status.INVALID_ARGUMENT);
  assert.ok(!(missing instanceof tether.Halted));

  const provider = await refused(tether.Run.start(options({ provider: "llama" })));
  assert.equal(provider.code, status.UNIMPLEMENTED);

  await tether.withRun(options(), async (run) => {
    const tool = await refused(
      run.complete({ model: "fake-1", messages: [tether.user("hi")], tools: ["teleport"] }),
    );
    assert.equal(tool.code, status.INVALID_ARGUMENT);
  });
});

test("the environment fills in what was not passed", async () => {
  // What `tether run -- <command>` sets for the agent it starts.
  process.env.TETHER_DIR = path.join(where, "runs");
  process.env.TETHER_POLICY = path.join(where, "deny.toml");
  const run = await tether.withRun(
    { provider: "fake", script: path.join(where, "script.json") },
    async (run) => run,
  );
  // The temporary directory is behind a symlink on some systems.
  assert.equal(
    fs.realpathSync(path.dirname(run.tracePath)),
    fs.realpathSync(path.join(where, "runs")),
  );
  assert.equal(trace(run)[0].data.policy, policy("deny"));
});

test("a long socket path is refused before starting the daemon", async () => {
  const limit = process.platform === "linux" ? 107 : 103;
  const socket = path.join(where, "界".repeat(36));
  const error = await refused(tether.Run.start(options({ socket })));
  assert.equal(error.code, status.UNAVAILABLE);
  assert.ok(error.message.includes(socket), error.message);
  assert.ok(error.message.includes(`${Buffer.byteLength(socket)} bytes`), error.message);
  assert.ok(error.message.includes(`allows ${limit}`), error.message);
  assert.match(error.message, /TETHER_SOCKET/);
  assert.equal(fs.existsSync(path.join(where, "tetherd.log")), false);
});

test("a long socket path in the private bind directory is refused", async () => {
  // The final name fits, but the daemon first binds at .<8 hex digits>/s.
  const limit = process.platform === "linux" ? 107 : 103;
  const padding = limit - Buffer.byteLength(path.join(where, ".00000000/s"));
  const parent = path.join(where, "x".repeat(padding));
  process.env.TETHER_SOCKET = path.join(parent, "s");
  const error = await refused(tether.Run.start(options()));
  assert.ok(error.message.includes(`${limit + 1} bytes`), error.message);
  assert.equal(fs.existsSync(parent), false);
});

test("no daemon and no binary is a clear error", async () => {
  delete process.env.TETHERD;
  process.env.PATH = "/nonexistent";
  const error = await refused(tether.Run.start(options()));
  assert.match(error.message, /neither tetherd nor tether is on PATH/);
});

/**
 * Post a note as the operator does: with the credential the daemon left
 * beside its socket, which the agent is not given.
 */
function post(run: tether.Run, text: string): Promise<{ id: string; outcome: string }> {
  const dir = path.join(where, "runs");
  const proto = path.join(__dirname, "..", "..", "proto", "tether.proto");
  const definition = protoLoader.loadSync(proto, { keepCase: true, enums: String });
  const loaded = grpc.loadPackageDefinition(definition) as any;
  const stub = new loaded.tether.v1.Tether(
    `unix:${path.join(dir, "tetherd.sock")}`,
    grpc.credentials.createInsecure(),
    { "grpc.default_authority": "localhost" },
  );
  const metadata = new grpc.Metadata();
  metadata.set(
    "x-tether-operator",
    fs.readFileSync(path.join(dir, "operator.token"), "utf8").trim(),
  );
  return new Promise((resolve, reject) => {
    stub.Steer({ run_id: run.id, text }, metadata, (error: unknown, posted: any) => {
      stub.close();
      if (error) reject(error);
      else resolve(posted);
    });
  });
}

test("steer returns the notes posted since the last call, and each once", async () => {
  const run = await tether.Run.start(options({ steerable: true }));
  await run.complete({ model: "fake-1", messages: [tether.user("Tidy up.")] });
  // Asking with nothing posted is fine, and leaves nothing in the trace.
  assert.deepEqual(await run.steer(), []);
  const first = await post(run, "skip the migration");
  const second = await post(run, "use the staging key");
  assert.equal(first.outcome, "POSTED");
  assert.deepEqual(await run.steer(), [
    { id: first.id, text: "skip the migration", by: "operator" },
    { id: second.id, text: "use the staging key", by: "operator" },
  ]);
  assert.deepEqual(await run.steer(), []);
  await run.finish();
  run.close();

  const events = trace(run);
  assert.equal(events[0].data.steerable, true);
  assert.deepEqual(
    events.filter((event) => event.type === "steer.note").map((event) => event.data.text),
    ["skip the migration", "use the staging key"],
  );
  assert.deepEqual(
    events.filter((event) => event.type === "steer.read").map((event) => event.data),
    [{ ids: [first.id, second.id] }],
  );
});

test("a run not started steerable takes no notes", async () => {
  const run = await tether.Run.start(options());
  await run.complete({ model: "fake-1", messages: [tether.user("Tidy up.")] });
  await assert.rejects(post(run, "hello"), { code: status.FAILED_PRECONDITION });
  const error = await refused(run.steer());
  assert.equal(error.code, status.FAILED_PRECONDITION);
  await run.finish();
  run.close();
  const events = trace(run);
  assert.equal("steerable" in events[0].data, false);
  assert.deepEqual(
    events.filter((event) => event.data?.server === "tether"),
    [],
  );
});

/** A program for an `[[agent]]` table, using this SDK as a launched program does. */
const LAUNCHED = `
const tether = require(${JSON.stringify(path.join(__dirname, "..", "src", "index"))});
(async () => {
  const run = await tether.Run.start({ policy: "ignored.toml", provider: "anthropic" });
  if (run.answerToken !== "") throw new Error("a launched program answers none of its own asks");
  if ("TETHER_ATTACH" in process.env) throw new Error("the launched run is taken once");
  await run.complete({ model: "fake-1", messages: [tether.user("Go.")] });
  const wrote = await run.callTool({
    id: "w1",
    name: "write_file",
    arguments: { path: "task.txt", content: process.env.TETHER_TASK },
  });
  if (wrote.isError) throw new Error(JSON.stringify(wrote));
  await run.finish(process.argv.slice(2));
  run.close();
})().catch((error) => {
  console.error(error);
  process.exit(1);
});
`;

test("a launched program takes the run it was launched for", async () => {
  // A run of this process's own first, so there is a daemon to ask.
  const first = await tether.Run.start(options());
  await first.finish();
  first.close();

  const dir = path.join(where, "runs");
  fs.writeFileSync(path.join(where, "agent.js"), LAUNCHED);
  fs.writeFileSync(
    path.join(where, "script.json"),
    JSON.stringify({ replies: [[{ type: "text", text: "On it." }]] }),
  );
  fs.writeFileSync(
    path.join(where, "tether.toml"),
    `${policy("deny")}
[[agent]]
name = "scribe"
command = ${JSON.stringify(process.execPath)}
args = ["agent.js", "--careful", "two words"]
provider = "fake"
script = "script.json"
reports_tools = true
`,
  );
  // A task a shell would act on, if one ever read it: all it could do is
  // make an empty \`marked\` file.
  const task = "write this down; $(touch marked) `touch marked`";
  const proto = path.join(__dirname, "..", "..", "proto", "tether.proto");
  const definition = protoLoader.loadSync(proto, { keepCase: true, enums: String });
  const loaded = grpc.loadPackageDefinition(definition) as any;
  const stub = new loaded.tether.v1.Tether(
    `unix:${path.join(dir, "tetherd.sock")}`,
    grpc.credentials.createInsecure(),
    { "grpc.default_authority": "localhost" },
  );
  const metadata = new grpc.Metadata();
  metadata.set(
    "x-tether-operator",
    fs.readFileSync(path.join(dir, "operator.token"), "utf8").trim(),
  );
  const result: any = await new Promise((resolve, reject) => {
    const request = { config_path: path.join(where, "tether.toml"), name: "scribe", task, dir };
    stub.Launch(request, metadata, (error: unknown, launched: any) => {
      stub.close();
      if (error) reject(error);
      else resolve(launched);
    });
  });
  assert.equal(result.launched, true);

  const tracePath: string = result.run.trace_path;
  const read = () =>
    fs
      .readFileSync(tracePath, "utf8")
      .split("\n")
      .filter(Boolean)
      .map((line) => JSON.parse(line));
  let events = read();
  for (let i = 0; i < 400 && events[events.length - 1].type !== "run.finished"; i++) {
    await new Promise((resolve) => setTimeout(resolve, 25));
    events = read();
  }
  const said = fs.readFileSync(tracePath.replace(/\.jsonl$/, ".log"), "utf8");

  // The launched run has the program's calls: it made no run of its own.
  const traces = fs.readdirSync(dir).filter((name) => name.endsWith(".jsonl"));
  assert.equal(traces.length, 2, "this process's run and the launched one");
  assert.equal(events[0].data.launched_from.agent, "scribe");
  assert.equal(events[0].data.launched_from.by, "operator");
  assert.ok(!JSON.stringify(events[0]).includes("write this down"));
  const calls = events.filter((event) => event.type === "tool.call").map((event) => event.data);
  assert.deepEqual(
    calls.map((call) => [call.server, call.name]),
    [
      ["tether", "launch"],
      ["sandbox", "write_file"],
    ],
    said,
  );
  assert.equal(calls[1].arguments.content, task);
  const workspace = tracePath.replace(/\.jsonl$/, ".workspace");
  assert.equal(fs.readFileSync(path.join(workspace, "task.txt"), "utf8"), task);
  // The program's arguments are the file's, and it finished its own run.
  assert.deepEqual(events[events.length - 1].data.outcome, ["--careful", "two words"]);
  assert.ok(!fs.existsSync(path.join(where, "marked")));
});
