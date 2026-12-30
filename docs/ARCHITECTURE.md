# Tether: Architecture

Living copy with diagrams: https://claude.ai/artifact/CbcSFqEjv5hF2yDRebCQmx

Tether is a Rust runtime that wraps any agent: every model call, tool call and
policy decision becomes an event in one append-only trace, and everything else
(replay, diff, eval, checkpoint) is built on that trace.

## Design rules

1. **The trace is the only state.** A run is reconstructable from its JSONL. No crate keeps state that is not also an event; checkpoints index the trace.
2. **Every side effect passes through policy.** Model calls, tool calls, file and network access go through `tether-policy` first; the decision is recorded whether allow, deny or ask.
3. **Every tool is an MCP tool.** The sandbox exposes `exec`, `read_file`, `write_file`, `list_dir` as an MCP server named `sandbox`.
4. **Nondeterminism is captured at the boundary.** Model responses, tool outputs, clock reads and random seeds are recorded on the way in, so replay substitutes them and core logic runs identically.
5. **The core has no opinion about the agent.** No prompt handling, no loop structure, no memory. The agent emits model and tool requests; Tether answers them.

## Run lifecycle

```
Created ──start──▶ Running ──agent done──▶ Finished
                    │  ▲
      policy.ask    │  │ answer: allow
                    ▼  │
                 Suspended ──deny or timeout──▶ Halted
                                                 ▲ │
              budget, kill switch, error ────────┘ │
              tether resume ◀──────────────────────┘ (back to Running)
```

Five states; only Running does work. A step inside Running is one agent turn:
a model request, zero or more tool calls, and the policy decisions around them.
Suspended waits for a human answer. Halted is terminal for this process but
resumable from the trace. Finished is the agent's own exit, never Tether's.
Every transition is a `run.state` event with its reason.

## Trace

See `TRACE_FORMAT.md` for the normative spec. Summary: one JSONL file per run,
one event per line, BLAKE3 hash chain, payloads over 32 KB in a
content-addressed sidecar keyed per message. `tether verify` checks chain and
blobs; `tether pack` bundles both into one tar.

## Policy engine

Rules in `tether.toml`, evaluated top to bottom, first match wins, default
`ask`. Loaded once per run and snapshotted into `run.created.policy` as the
full text of the file, comments included, so a trace says what rules the run
was held to and the policy can be rebuilt from the trace alone.

```rust
pub trait Policy: Send + Sync {
    fn decide(&self, call: &ToolCall, ctx: &RunCtx) -> Verdict;
    fn decide_model(&self, req: &ModelRequest, ctx: &RunCtx) -> Verdict; // default: allow
    fn snapshot(&self) -> Option<String>; // full TOML; default: None
}
pub struct Verdict { decision: Decision, rule: Option<String>, on_timeout: OnTimeout }
pub enum Decision { Allow, Deny { reason: String }, Ask { prompt: String } }
```

`RulePolicy` is the `[[rule]]` tables of `tether.toml` as a `Policy`:

```toml
[[rule]]
name = "no-rm"                                  # optional; default "rule-N" by position
match = { tool = "sandbox.exec", argv0 = "rm" } # every key given must match
action = "deny"                                 # allow | deny | ask
reason = "deleting files is off limits"
```

| `match` key | Matched against |
| --- | --- |
| `tool` | The qualified name `<server>.<tool>`, so the built-in tools are `sandbox.exec`, `sandbox.write_file` and so on. Matched as a name: `*` covers a `/` too |
| `argv0` | The file name of `arguments.argv[0]`: `rm`, `/bin/rm` and `./rm` are all `rm` |
| `path` | `arguments.path` with `.` and `..` resolved. A path that climbs out of where it started matches every `deny` and `ask` with a `path`, and no `allow` |
| `server` | The id of the server that owns the tool, matched as a name |

Each key takes one glob or a list. `*` and `?` stay within one path segment,
`**` crosses `/`. A key left out matches anything, so a rule with no `match`
is a catch-all. The matched rule's name is recorded in `policy.decision.rule`;
a call no rule matches is an `ask` with `rule` null. Unknown keys, duplicate
names, empty patterns and patterns over 1024 characters are load errors, so a
typo cannot quietly widen a rule.

A `deny` or an `ask` matches `argv0` and `path` without regard to letter
case, because many filesystems resolve names that way and `SECRETS/` would
otherwise walk past a deny on `secrets/**`. An `allow` matches as written.
Matching is a table over pattern and text, linear in each, with no
backtracking: the text is the agent's and the pattern may come from a trace.

The built-in tools take their arguments as a JSON object and nothing else.
A list would be read into the same fields by position, with no `argv` or
`path` for a rule to match on.

Rules match what a call says, not what it will do: `argv0 = "rm"` does not see
`sh -c "rm -rf ."`. Deny by default and allow narrowly where that matters.

`Ask` suspends the run and emits `policy.ask`. The answer comes from the CLI
prompt, the SDK `Answer` RPC, or, unattended, a timeout (default 600 s) that
moves the run to Halted, resumable once someone answers. A rule may set
`on_timeout = "deny"` for fire-and-forget jobs.

```rust
#[async_trait]
pub trait Answerer: Send + Sync {
    async fn answer(&self, ask: &AskRequest) -> AskOutcome; // Answered { allow, answered_by } | Unanswered { waited_secs }
}
```

The run hands each ask to its `Answerer` and waits. The answerer owns the
waiting, timeout included, so the core never touches a timer and replay can
substitute the recorded `policy.answer`. A yes dispatches the call. A no gives
the agent an ordinary failed tool call and the run goes on; for a model call
there is nothing to hand back, so a no halts. `ask_timeout_secs` in `[budget]`
sets the wait. `Unattended` is the answerer for a run nobody is watching:
every ask goes unanswered at once.

`tether run --script <file> --policy <tether.toml>` uses the terminal: the
prompt goes to stderr and `y` or `n` is read from stdin. Closed stdin counts
as nobody there. Until the SDK boundary exists, `tether run` plays a scripted
agent: the script gives the task and the model's replies, and the tool calls,
policy, sandbox and trace are real.

Budgets come from the `[budget]` table: `max_tokens`, `max_usd`,
`max_wall_secs` and `max_tool_calls`, each optional. All four are checked
before every model and tool call, ahead of the call's first event, and a
spent one halts the run with a `run.state` reason naming its key. A budget is
spent when what has been used reaches the limit, so `max_tool_calls = 400`
allows exactly 400 calls. Tokens, dollars and wall time are only known once a
call returns, so the call that crosses one of those completes and the next is
refused; a long-running tool is not interrupted. Only dispatched tool calls
count, not denied ones. A `budget.tick` follows every call.

The kill switch stops a run from outside. Two things trip it: SIGINT (Ctrl-C
in `tether run`) and a halt file, `<run>.halt` beside the trace, which trips
it by existing (`touch run_123.halt`). Tripping only sets a flag. The run
loop looks at it ahead of every model and tool call and while it waits on an
`ask`, and halts there with a `run.state` reason of `kill switch: SIGINT` or
`kill switch: halt file <path>`. A run is therefore never stopped in the
middle of writing an event. A call already in flight is not interrupted: it
finishes, its result is recorded, and the run halts at the boundary after it.
A second Ctrl-C exits at once, for a run stuck inside a long call. The halt
file is left in place; remove it before resuming.

The engine decides; it does not inspect model output for intent and it does
not sandbox. The sandbox enforces.

## Sandbox

```rust
#[async_trait]
pub trait Sandbox: Send + Sync {
    fn backend(&self) -> &'static str; // "process", "docker"
    async fn start(&self, spec: &SandboxSpec) -> Result<Handle>;
    async fn exec(&self, h: &Handle, cmd: Exec) -> Result<ExecResult>;
    async fn read(&self, h: &Handle, path: &Path) -> Result<Vec<u8>>;
    async fn write(&self, h: &Handle, path: &Path, data: Vec<u8>) -> Result<()>;
    async fn snapshot(&self, h: &Handle) -> Result<SnapshotId>;
    async fn stop(&self, h: Handle) -> Result<()>;
}
```

| Backend | Phase | Isolates | Does not isolate |
| --- | --- | --- | --- |
| `process` | v0.1 | cwd jail, env scrub, time limit, rlimits; on Linux also a memory cap, a seccomp deny list and no internet sockets under `Network::None` | Kernel, filesystem outside the jail by absolute path, network on macOS. **Not a security boundary.** |
| `docker` | v0.2 | Filesystem (only the workspace is mounted), network namespace, resource limits; snapshot via `commit` | Kernel (shared) |
| `firecracker` | v1.0 | Kernel, memory, devices; VM snapshot | Side channels, hypervisor bugs |

What `process` does, by platform:

| Setting | Linux | macOS |
| --- | --- | --- |
| Workspace cwd, env scrub, `read`/`write` path check | yes | yes |
| `time_limit_secs`: kills the command and its process group | yes | yes |
| `cpu_time_secs` (`RLIMIT_CPU`), `max_open_files` (`RLIMIT_NOFILE`) | yes | yes |
| `memory_bytes` (`RLIMIT_AS`) | yes | refused at `start` |
| seccomp deny list, `no_new_privs` | yes | no |
| `Network::None` | internet sockets refused | not enforced |
| `Network::Allowlist` | refused at `start` | refused at `start` |

The seccomp filter is a deny list returning `EPERM`: tracing and reading
other processes, mounts and `chroot`, `unshare` and `setns` (namespaces made
through `clone` flags are not covered), kernel modules, `reboot`,
`bpf`, `perf_event_open`, keyrings, setting the clock, and `io_uring`.
Everything else is allowed, so ordinary build and test commands run
unchanged. `memory_bytes` caps address space, not resident memory, so
runtimes that reserve large virtual ranges (Go, the JVM, Node) need a
generous value. `cpu_millis` is a CPU share for the container backends and
`process` ignores it. A limit the platform cannot enforce is refused at
`start` rather than ignored, with the one exception in the table.

`docker` (cargo feature `docker`) keeps one long-lived container per sandbox
and drives it through the `docker` command line, so it adds no dependency.

| Setting | What the container gets |
| --- | --- |
| `workspace` | Bind-mounted at `/workspace`, the working directory and the only host path visible |
| `Network::None` / `All` | `--network none` (loopback only) / the default bridge |
| `Network::Allowlist` | Refused at `start` |
| `cpu_millis`, `memory_bytes` | `--cpus`, `--memory` with no swap |
| `cpu_time_secs`, `max_open_files` | `--ulimit cpu`, `--ulimit nofile` |
| `time_limit_secs` | `timeout -s KILL` inside the container, so the kill reaches the command |

Commands run as the host user, so files written to the workspace belong to
whoever runs Tether, with every capability dropped and `no-new-privileges`
set. `read` and `write` go through the container rather than the host's
filesystem: a symlink an agent plants in the workspace resolves inside the
container and cannot point the host at its own files. `snapshot` commits the
container to an image and returns the image id; it holds the container's own
filesystem, not the workspace, which is a mount and stays on the host.
`DockerSandbox::with_image` starts from a tag or a snapshot id. The image
needs `sh`, `sleep`, `timeout`, `cat`, `mkdir` and `dirname`; the default is
`debian:stable-slim`.

Backends that cannot snapshot return `Unsupported`; resume then replays writes
from the trace into a fresh sandbox.

## Tool layer

`tether-mcp` defines one `McpClient` trait (`list_tools`, `call`, `servers`,
`shutdown`) and three implementations: the built-in `sandbox` server
(in-process, `exec`, `read_file`, `write_file`, `list_dir`), `ExternalServer`
(an MCP server over stdio or streamable HTTP, through `rmcp`), and `Registry`,
which holds any number of the other two and is what the run talks to.

At run start every `[[mcp_server]]` in the policy is connected: `initialize`,
a check that the negotiated protocol version is one this build supports,
`tools/list`. The registry merges the lists, built-in server first; a name
that collides is exposed as `<server>__<tool>` for the later server, so the
sandbox keeps its bare names. The merged list goes into `run.created.tools`
with the owning server on each entry, and `run.created.mcp_servers` records
each server's transport, negotiated protocol version and reported name.

Routing for every call: `tool.call` event (with `server` filled in), policy
decision, dispatch to the owning server under its own name for the tool,
`tool.result`. A deny produces a `tool.result` with `is_error = true`. A call
past the server's `timeout_secs`, a JSON-RPC error, and a tool the server
does not have all come back the same way; none of them halts the run. Rules
see every tool as `<server>.<tool>`, whichever name the agent called it by,
and may match on `server` alone.

Stdio servers are child processes with a scrubbed environment: `PATH`, so
the server can find its interpreter, and the variables the policy's `env`
list names. Nothing else reaches them. They stop when the run finishes or
halts. `timeout_secs` bounds the `initialize` handshake as well as each call,
so a server that never answers fails the run at start and does not hang it.

An HTTP server's `headers` are sent with every request. The policy file is
recorded whole in `run.created.policy`, so a token must not be written in
it: a header value takes `${NAME}`, filled in from Tether's environment when
the server is connected, and a name that is not set fails the connect.

Every external tool is `external = true`, so replay returns the recorded
result and connects to nothing; `tether replay` of a trace with external
calls starts no server. The paths that go live are different. `tether resume`
connects the servers the recorded policy names before it carries on, and a
replay with `--live-after-divergence` (so `tether eval --system` too)
connects them at the moment it leaves the recording, not before. Neither
makes an external call a second time.

Those servers come out of the trace, and a trace can come from anyone: its
recorded policy could name any command. So the live paths start a server
only if it is in a `--policy` file the user passed, or the user passed
`--trust-recorded-servers`, and they print what each server runs or
connects to first. Otherwise `resume` refuses, and a live replay or eval
carries on without them: a call to one of their tools comes back as a
failed call that says why.

The client is `rmcp` 3.11 (`client`, `transport-child-process`,
`transport-streamable-http-client-reqwest`). It sits behind the `rmcp` cargo
feature, on by default; a build without it refuses any `[[mcp_server]]` with a clear
error. Tether ships no tools beyond the sandbox server.

## Model adapters

```rust
#[async_trait]
pub trait ModelAdapter: Send + Sync {
    fn id(&self) -> &str;
    async fn complete(&self, req: CompletionRequest) -> Result<Completion>;
    fn price(&self, model: &str, usage: &Usage) -> Option<Price>; // usd plus pricing table version
}
```

| Adapter | Phase | Notes |
| --- | --- | --- |
| `anthropic` | v0.3 | Messages API over HTTP, tool use; streaming collapsed to one event with `ttft_ms`; key from `ANTHROPIC_API_KEY` |
| `openai_compat` | v0.3 | Chat Completions shape over HTTP, for OpenAI and the servers that copy its endpoint; server from `OPENAI_BASE_URL`, key from `OPENAI_API_KEY`; cargo feature `openai_compat` |
| replay | v0.3 | Not in `tether-models`: the stand-in built by `tether-core::replay`, which returns recorded `model.response` events |
| `fake` | v0.1 | Scripted responses for tests; no API key |

Adapters see message content in full and know nothing about the trace:
`CompletionRequest` and `Completion` carry real messages, and `tether-core`
turns them into `model.request` and `model.response` events by storing each
message as a blob. Latency is measured by the core through `Clock`.

Tether never modifies prompts. `model.request` records Tether's form;
`model.response` records Tether's form plus the raw provider body as a blob.

A message is a role and a list of blocks: `text`, `tool_use`, `tool_result`,
and `provider`. A `provider` block is one only its provider understands,
kept as the provider's own JSON: reasoning blocks with their signatures,
server tool results, fallback markers. An adapter sends such a block back
unchanged to the provider that made it and leaves it out for any other. This
matters because the Anthropic API rejects a conversation whose earlier
reasoning blocks were altered or dropped from the middle, so an agent should
append each reply to its history exactly as it received it.

A `Completion` also carries `stop_reason` in the provider's words and the
`model` that answered. An agent should read `stop_reason` before acting:
`refusal` and `max_tokens` are successful responses that are not finished
answers. `model` can differ from the one asked for after a provider-side
fallback, and the call is priced as the model that answered.

The `anthropic` adapter:

- **Request.** `params` passes through as the body's other fields
  (`max_tokens`, `thinking`, `output_config`, `fallbacks` and so on), so the
  agent decides them. The adapter adds only `max_tokens` when none is given.
  Leading system messages become the `system` prompt; a `tool` message
  becomes a user turn of `tool_result` blocks. Beta headers are set on the
  adapter with `.beta(...)`.
- **Response.** Streamed by default. The event stream is collapsed into the
  message a non-streaming call would have returned, `raw` is the whole stream,
  and `ttft_ms` is the time to the first content. An event type the adapter
  does not know is skipped; a content delta it does not know is an error,
  because guessing would corrupt a block that must go back unchanged.
- **Errors.** A rate limit, overload or server error is retried twice with
  backoff, honouring `retry-after`; anything else is a `ModelError::Api` with
  the status, error type, message and request id. Retries happen inside one
  `model.request`, so the trace shows them only as latency. Nothing is
  retried once a response has started.
- **Version.** Each release pins one API version (`2026-10-21`), which no
  longer accepts `temperature`, `top_p` or `top_k`.

The `openai_compat` adapter talks to any server with an OpenAI-style
`/chat/completions`: OpenAI, a hosted gateway, or a local server. It is
behind the `openai_compat` cargo feature of `tether-models`, which the
`tether` and `tetherd` binaries turn on by default.

- **Request.** `params` passes through as the body's other fields. The
  adapter adds only `stream` and, when streaming, `stream_options` asking for
  usage in the last chunk. System messages stay in the conversation as
  `system` messages. An assistant turn carries its `tool_use` blocks as
  `tool_calls`, with arguments as JSON text. Each `tool_result` block becomes
  a `tool` message of its own.
- **Response.** Only the first choice is read. Streamed by default and
  collapsed into the body a non-streaming call would have returned.
  `stop_reason` is the choice's `finish_reason`, so it reads `stop`,
  `tool_calls`, `length` or `content_filter` here, not Anthropic's words.
  Tokens read from the cache are counted inside `prompt_tokens` on the wire;
  the adapter takes them out of `input_tokens` and reports them as
  `cache_read_tokens`, the way every other adapter does.
- **What the shape cannot carry.** A tool result has no error flag, so
  `is_error` is not sent. Reasoning text that some servers return beside the
  answer is not put in the message, because servers disagree on whether it
  may be sent back; it is still in the raw body. A refusal is kept as a
  `provider` block and goes back in the message's `refusal` field.
- **Errors.** As for `anthropic`: a rate limit or server error is retried
  twice with backoff, anything else is a `ModelError::Api`.
- **Credentials.** `OPENAI_BASE_URL` is the address `/chat/completions` is
  appended to and defaults to OpenAI's. `OPENAI_API_KEY` is sent as a bearer
  token; it may be left out for a server that needs none.

Prices live in `crates/tether-models/pricing.toml`, dollars per million
tokens, with a `version`. The cost of each model call and that version are
recorded in the `budget.tick` after it. A model missing from the table has no
price: its calls do not count toward `max_usd` and its ticks carry no price.
The built-in table has rows for Anthropic models only, so calls through
`openai_compat` are unpriced until a table is given. `Pricing::from_toml`
loads a different table, and the adapters' `from_env` reads one from the file
named in `TETHER_PRICING`; it replaces the built-in table whole. Two things are under-counted:
one-hour cache writes are priced as five-minute ones, and Claude Haiku 5.5's
higher rate for prompts over 100K tokens is not modelled.

Tool names go to the provider as they are. The APIs accept only letters,
digits, `_` and `-`, which is why the registry prefixes a colliding name with
two underscores (`github__create_issue`) and not a dot. A server whose own
tool names use other characters is not renamed, and the provider will reject
the request.

## Checkpoint, resume, replay

All three re-run the core loop while feeding it recorded answers.

- **Checkpoint:** every N steps (default 1) a `checkpoint` event with the step and, if supported, a sandbox `SnapshotId`. The trace up to that seq is the checkpoint. See "Checkpoints" below.
- **Resume:** go back to the last checkpoint, restore the snapshot (or replay writes into a fresh sandbox), rebuild message history from `model.*` and `tool.*` events, and continue live in the same trace after a `run.state` of `running` with reason `resumed`. See "Resume" below.
- **Replay:** run a trace again, answered from the recording: requests matched to recorded responses by message hash, recorded tool results and human answers given back, timings restored; no network, no cost. Policy is re-evaluated live, which is how a policy change is tested against old runs. See "Replay" below.
- **Rerun:** start the agent's own program again and answer what it asks from a recording, for as long as it asks what it asked before; halt at the first request the recording has no answer to, or go live there. A fork made this way is the program, and takes notes. See "Rerun" below.
- **Diff:** align two traces by step and report where model requests, tool calls or policy decisions diverge. See "Diff" below.

Where determinism breaks: a changed prompt stops replay at the divergence
(or goes live with `--live-after-divergence`); tools marked `external` return
the recorded result and are never re-invoked; clock, random and env go through
`Clock` and `Rng` traits satisfied from `nondeterminism` events; agent-side
nondeterminism is out of scope and shows up in diff as the agent's own change.

### Replay

`tether-core::replay` answers a run from a recording. `Recording::load` reads
and verifies a trace; `Recording::parts` builds stand-ins for everything a
run asks of the outside:

| Stand-in | Gives back | Matched on |
| --- | --- | --- |
| model | the recorded `model.response`, its price, or the provider's recorded error | the request's message hashes |
| tools | the recorded `tool.result`, whole even if it had spilled to a blob | tool name and arguments |
| answerer | the recorded `policy.answer`, in order | order |
| timeline | `ts`, `latency_ms`, `duration_ms`, `wall_secs_used`, checkpoint snapshot ids | the same kind of event within the same call |

Policy is the one thing not played back. The replay evaluates the recorded
policy file again, or another one, so a changed policy can be tried against
an old run. A trace with no policy file plays back its recorded decisions.

A replay **diverges** the first time it is asked something the recording
cannot answer: a model request whose messages hash differently, a tool call
it has no result for (including a call the recording denied and so never
ran), or an ask it has no answer to. From then on each stand-in hands over
to its live counterpart if it was given one (`Live`), and fails if not.
Before the live tools run their first call they are brought up to date by
running again the calls that had been replayed; tools marked `external` are
never run again. A stricter policy is not a divergence: denying a call needs
nothing the recording lacks, so the replay runs to the end and `tether diff`
shows which decisions changed.

Halts that came from outside the run are replayed from their recorded
reason, since nothing else in the trace says they happened: an unanswered
ask (`ask unanswered after N s`), the kill switch (`kill switch: ...`) and a
provider error (`model error: ...`).

The stand-ins hold the recorded events, not the content behind them. A
response's message and raw body, and a tool result that spilled to a blob,
are read from the store when the replay hands that one back, and not kept
after. A recording therefore costs the memory of its events, whatever its
blobs weigh and however many events name the same one: a trace of 150
responses that all name one 8 MB body replays in about 45 MB, where holding
each response's body took 1.3 GB. Every blob a replay may be asked for is
checked once when the stand-ins are made, so one that is missing or changed
is an error at the start and not part of the way through.

The core only answers. Whatever asks is outside it, in keeping with design
rule 5: either the original agent run again, or `tether replay`, which
re-issues the recorded requests and tool calls in order.

```
tether replay <run.jsonl> [--out <path>] [--policy <tether.toml>]
              [--system <text>] [--live-after-divergence [--script <file>]]
```

It writes a new trace, `<run>.replay.jsonl` by default, with its own run id.
`tether diff` of a trace and its replay is empty, and stricter than that:
every event is equal but for the run id and the hash chain. `--system`
replaces the system prompt of each replayed request, which diverges at the
first one. `--live-after-divergence` then carries on as a plain tool loop
against the live model (the recorded provider, or `--script` to stand in for
it) and real tools in a fresh workspace beside the new trace, never the
recorded run's. Without it the replay stops where it diverged and exits 1.
Request headers are not in a trace, so the one beta header the Anthropic
adapter needs for a recorded `fallbacks` field is added back by name.

### Rerun

A replay never starts the agent: its requests are read out of the trace.
`tether rerun <run> -- <command>` starts the program, so a change to the
agent's code is something a recording can be put to.

It is a replay with another driver. The daemon makes a run (`Rerun`) whose
model, tools and answerer are the ones `ReplayParts` builds, with the live
half built too, and starts nothing itself. The command is started with the
run in `TETHER_ATTACH`, as a launched program is, so the first run the
program makes is this one. What it asks is matched as a replay matches: a
model request by the hashes of its messages, a tool call by name and
arguments, timings and prices restored. The run's `run.created` names the
recording in `parent` with `mode: "rerun"`, and its trace is whole: nothing
is kept by reference.

Three things can happen to a request. The recording has its answer, and
gives it. The recording has given everything it had, and the run is live
from there in a fresh workspace rebuilt from the recorded writes, which is
not a divergence. Or the recording has answers left and none for this: the
request is recorded, and the run halts with the reason `diverged`, naming
the request and the first message that differs. With
`--live-after-divergence` it goes live there instead. While a run is on its
recording it takes no note and no budget amend: either would be something
the recording did not have.

`tether fork <run> --at N --rerun -- <command>` is a rerun to the end of
step N and live from there whatever the recording still holds. The fork
point is in the fork's own trace, as a `run.state` of `running` with the
reason `forked`; a `--policy` and a `--note` take effect there, and the
program's next `steer()` has the note. A program that diverges before the
end of step N never reached the fork point and is halted. For a run made by
`Launch` the command can be left out: the daemon starts the `[[agent]]`
table the run was launched from, with the task given again and checked
against the recorded hash, and records a launch of its own. `Fork` with
`rerun` on the daemon and on the phone is that.

A rerun is refused, before a daemon or a program is started, for a run
whose tools Tether did not run: a `model_only` run and a run through the
endpoint. That program runs its own tools, and started again it would run
them for real while its model calls came from the recording. A plain fork
and a resumed run are refused too, since Tether's loop and not the program
carried those on. `tether eval --rerun` is this over a suite; see "Eval".

### Checkpoints

A step is complete when the agent asks for its next completion, so that is
when its checkpoint is written: after the step's last `budget.tick` and
before the next `model.request`. It is written ahead of the kill switch and
budget checks, so a run halted between steps still has the step it finished.
A run halted inside a step resumes from the checkpoint before it. The last
step of a finished run gets no checkpoint, because nothing resumes a finished
run.

`RunConfig::checkpoint_every` sets N; 0 writes none. `snapshot` is the
sandbox's own state when the backend can capture it: an image id from
`docker`, null from `process`, and null when a snapshot fails, which is
logged and does not stop the run. With a null snapshot, resume rebuilds the
sandbox by replaying the trace's writes.

Each `docker` snapshot is a committed image, one per checkpoint, labelled
`tether=snapshot`. They are not cleaned up; remove them with
`docker image prune --all --filter label=tether=snapshot`, or raise N.

The run loop reaches the sandbox through `RunDeps::sandbox`, which also puts
the backend's name in `run.created.sandbox`.

### Resume

`tether resume <run.jsonl> [--policy <tether.toml>] [--script <file>]` carries on a run that halted or
crashed. It appends to the same trace; nothing already written changes, and
the hash chain runs unbroken across the resume.

1. **Repair.** A crash can leave half an event at the end of the file. A last
   line with no newline was never a complete event and is dropped. The trace
   is then verified, and a trace that fails is not appended to.
2. **Go back.** The run returns to its last checkpoint, or to its start if it
   has none. Budgets used so far come from the trace at that point; limits
   come from the policy. Elapsed time carries on from the checkpoint, so time
   spent halted is not counted.
3. **Rebuild the sandbox.** With a null snapshot the tool calls that ran
   before the checkpoint are run again, in order, in a fresh workspace
   `<run>.resume-<n>.workspace`. Tools marked `external` are not run again.
   The halted run's own workspace is left as it was.
4. **Mark.** `run.state` `running`, reason `resumed`, in the checkpoint's step.
5. **Carry on.** The step that was under way is done again from its
   `model.request`, whose messages are read back from the blob store. If the
   run halted between steps, the next request is built from the finished
   step's request, reply and tool results.

The step that was under way therefore appears in the trace twice: once
abandoned, once done. `tether_trace::effective` gives the events of the run
as it finally went, leaving out the stretch between each resume's checkpoint
and its marker. `tether diff` compares that, so a resumed run and one that
was never interrupted do not diverge.

`Run::resume` in the core does steps 2 and 4 and reopens the trace;
`Recording::resume_plan` works out the rest, and `tether_core::resume` puts
steps 1 to 4 together for the two callers there are. As with replay, what
asks is outside the core: with no agent attached, step 5 is a plain tool
loop, `tetherd::unattended`, which `tether resume` runs in the terminal.

The daemon's `Resume` RPC is the same resume for a caller that is not at
the terminal. It takes the operator credential, works on a run the daemon
holds or on a trace in its directory, and returns when the marker is
written; the daemon then carries the run on itself with that loop, to
`run.finished` or to its next halt, and asks it raises on the way wait for
`Answer` as any do. The run's agent is not brought back: whatever was
driving it has had its call refused and is gone. Three things `tether
resume` allows are refused here. A run whose tools were its agent's cannot
be carried on by anyone but that agent. A trace the daemon did not hold is
not trusted to start MCP servers. And a scripted model is only there for a
run the daemon still holds.

`Resume` may carry an answer to the ask the run halted on. Going back to
the checkpoint abandons that ask with the rest of the step, and the step
done again raises it under a new seq. The answer is given to that ask if it
is about the same tool with the same arguments, and recorded there with who
gave it. If the model does the step another way, the answer answers nothing
and the new ask waits like any other: a person approved one call, not
whatever came in its place.

`--policy` holds the run to another policy from the resume on: a raised
budget after a budget halt, or other rules. What the run had used of its
budgets still comes from the trace, and only the limits are the new
policy's. The change is in the trace: the resume marker carries the new
policy file whole (`TRACE_FORMAT.md`, "Resumed runs"), so a reader can tell
which decisions were made under which policy. `run.created` keeps the
policy the run started under. A policy equal to the one in force is not a
change and nothing is recorded. The next resume carries on under the
changed policy unless it is given another.

What reads a trace's policy reads the one in force at each event:
`tether policy test` with no `--policy` puts each call to the policy that
was in force when it was made, the viewer shows a decision's rule from that
policy, and `tether diff` says two runs were held to different policies if
any of them differs. The servers a `--policy` file names are the user's to
start, so `--trust-recorded-servers` is not needed with it.

Limits today:

- Without `--policy` the run is held to the policy it had, so a run halted
  by a spent budget halts again at once. A trace with no policy file needs
  one given.
- `--policy` cannot change the MCP servers a run has. The tool list is
  recorded once, in `run.created`.
- Only the `process` sandbox, so only the replay-the-calls path. Restoring a
  `docker` snapshot is not wired into the CLI.
- A `<run>.halt` file must be removed first, or the run would halt again.
- A resumed trace cannot be replayed yet.
- Doing a step again costs its model call again, and the model may answer
  differently from the abandoned attempt.

### Pack

`tether pack <run.jsonl>` writes `<run>.tar`: the trace and the blobs it
refers to, in one plain, uncompressed tar that any tar tool can read.
`tether unpack <run.tar>` turns it back into the two.

- The trace is verified before it is packed and after it is unpacked. A
  trace that fails is not packed, and an unpack that fails leaves nothing
  behind.
- Only blobs the trace refers to go in. Anything else in the blob store is
  left out.
- Packing the same trace twice gives the same bytes: entries are in a fixed
  order with no times or owners.
- Unpack accepts exactly two kinds of entry, one `<run>.jsonl` and blobs
  under `<run>.blobs/blake3/`, and checks every path before writing
  anything. A tar with any other entry, the same entry twice, or a path
  that would land outside the target directory, is refused. Nothing is
  overwritten.
- Neither holds an entry in memory. Pack writes the trace into the tar as
  it reads it, and unpack reads the tar once for its names and again to
  write each entry straight to its file, so a pack of any size is opened
  in the memory of one buffer.

`inspect`, `verify`, `diff` and `replay` take a `.tar` wherever they take a
`.jsonl`. They unpack it into a scratch directory, removed afterwards, so
reading a pack also verifies it. A replay of `run.tar` writes
`run.replay.jsonl` beside the tar. `resume` appends to a trace and so needs
it unpacked.

### Diff

`tether diff <a> <b>` compares what two runs did, not when or how fast.
Within each step it lines up, in order:

| Event | Compared | Not compared |
| --- | --- | --- |
| `model.request` | message hashes, model, tools, params | provider |
| `tool.call` | name, arguments | id, server |
| `policy.decision` | outcome; for an `ask`, how it was answered | rule name, reason, budget |

and then how the runs ended: the last `run.state` and the outcome in
`run.finished`. It prints one line per step, the first divergence with both
sides, and for a request whose messages differ, the two messages read from
each trace's blobs. Exit status is 0 when the traces agree, 1 when they
diverge and 2 when one cannot be read or fails verification.

Left out on purpose: `ts`, `latency_ms`, `duration_ms`, budgets, hashes and
provider-assigned ids, which differ between any two live runs. A model's
reply is not compared directly either. It shows up in the next request's
message hashes, or in how the run ended if it was the last word. `provider`
is left out so that a replay, whose adapter is not the original one, still
compares equal. A different rule reaching the same outcome is not a
divergence; a changed policy is noted in the header and matters only where a
decision changes.

Alignment within a step is by position, so one extra tool call shifts
everything after it in that step. The first divergence is the one to read;
after it the runs are doing different things.

`tether diff <a> <b> --decisions` reads the same comparison for one thing:
every policy decision that differs, not only the first divergence, with the
rule on each side.

```
1 decision differs, 3 the same, 1 in one run only

step 2  exec {"argv":["rm","notes.txt"]}
  a (seq 16): ask, answered yes by cli, rule no-rm
  b (seq 16): deny, rule nothing: locked down

in one run only, with nothing to set beside it:
  step 3, a (seq 21): allow, no rule  model request to fake-1
```

Each entry names the call the decision is about, then each side's outcome,
how an ask was answered and by whom, the rule that matched and the reason
of a deny. The pairing is the diff's own, so "differs" means what it means
there: another outcome, or an ask answered the other way. A decision one
run made where the other has nothing, because it stopped earlier or went
another way, is listed apart and not counted as differing. When the runs
also differ in what they did, a last line says from which step, since
decisions lined up by position after that point may not be about the same
call. The exit status is the diff's: 0 only when the traces agree in
everything compared.

It is the two-trace counterpart of `tether policy test`. That command asks
what a policy file would decide about one recording and runs nothing; this
one compares two runs that happened, a recording and its replay under
another policy for instance, and so also shows asks answered differently
and where the second run stopped.

### Policy test

`tether policy test <run> [--policy <tether.toml>] [--json]` answers "which
decision would this policy change" without running anything. It reads the
trace, puts every recorded `tool.call` to the policy as the run loop put it
(the same call, step, agent and budget), and prints one row per call:

```
step  seq  tool                recorded        rule    new    rule
   1    6  sandbox.write_file  allow           writes  allow  writes
   2   15  sandbox.exec        ask: yes (cli)  no-rm   deny   no-rm   changed
           {"argv":["rm","notes.txt"]}
           deny: deleting is off limits

1 of 2 decisions changed
```

The left side is the `policy.decision` in the trace, with how an ask was
answered; the right is what the policy given decides now. A row is changed
when the outcome differs: `allow`, `deny` or `ask`. A different rule
reaching the same outcome is shown and is not a change, as in `diff`. A
changed row is followed by the call's arguments and the new reason. The
exit status is 0 when nothing changed, 1 when something did and 2 when the
trace or the policy cannot be read, so a policy edit can be checked against
recorded runs in CI; `--json` prints one report with `report_version`,
`calls` and `totals`. Without `--policy` the trace's own recorded policy is
tried, which should change nothing.

It is a function of the trace and the policy file and nothing else: no
model, no tool, no sandbox, no new trace. That is also its limit, in three
ways:

- Only rules are tried. A changed `[budget]` or `[[mcp_server]]` is not.
- Only tool calls have rows. Rules do not match model calls.
- Only the calls the recording has can be tried. After the first changed
  decision the agent might have done something else; `tether replay
  --policy` shows how far the recording carries under the new policy.

A call to a tool nothing listed was refused by the run loop before any
policy saw it, and is shown refused the same way on both sides. A
model-only run has no tool calls, and the output says that and not "no
decision changes". For a resumed run the calls are those of the run as it
finally went.

### Long traces

There is no index over a trace. The plan allowed for a SQLite one for
`inspect` and `diff` on traces over 100k events, to be measured before it was
built. Measured at v0.3, on an Apple M1 Max with a release build, on traces
made by `gen_trace` (an example in `tether-trace`) at about 400 bytes an
event:

| Events | File | `inspect` | `verify` | `diff` | `diff` memory |
| --- | --- | --- | --- | --- | --- |
| 100,000 | 41 MB | 0.5 s | 0.2 s | 0.5 s | 190 MB |
| 1,000,000 | 409 MB | 5.1 s | 2.1 s | 5.0 s | 1.8 GB |

Every command reads and checks the whole file at about 200,000 events a
second. `inspect` and `verify` hold one event at a time and stay under
10 MB. `inspect` piped into `head` returns at once.

So the index was not built. What it would speed up is going straight to one
step or one event, and no command does that yet. The cost that does grow is
`diff`'s memory: it holds both traces whole, about 900 bytes an event. That
is fine at 100k events and heavy at a million, and an index would not change
it. The fix, when a trace that long turns up, is for `diff` to keep only the
fields it compares as it reads.

### Eval

`tether eval <suite>` replays a suite of recorded tasks and checks each new
trace against assertions. It is replay, diff and a table: there is no eval
state and nothing in `tether-core` knows about it.

A suite is a directory:

```
suite/
  eval.toml
  write-hello.jsonl        a recorded task, named by its file
  write-hello.blobs/
  count-lines.tar          or a packed one
```

```toml
# eval.toml
[defaults]                 # for every task
no_deny = true
max_steps = 8

[task.write-hello]         # for one task; a field here replaces the default
outcome = "hello.txt"
max_usd = 0.05
tool_called = ["write_file"]
tool_not_called = ["exec"]
file_contains = [{ path = "hello.txt", text = "hello" }]
```

Each task is replayed as `tether replay` would, into `<suite>/.eval/` or
`--out`. With `--system` or `--model` the replay runs with
`--live-after-divergence`, so the task is asked again under the change from
the first request that differs, with real tools in a fresh workspace. Those
calls are billed. With neither, nothing goes live and no credentials are
needed: the suite checks its own recordings. `--policy` holds every task to
another policy. An ask made live goes unanswered, since nobody is attending
twenty tasks, so it halts that task.

`--model` asks a different model through the recorded provider. A request is
matched to the recording by its messages alone, so the changed model is
declared a divergence at the first request; `tether replay` takes the same
flag.

Assertions read the new trace and nothing else: no workspace is inspected and
no model judges the answer.

| Assertion | Passes when |
| --- | --- |
| (always) | the run's last state is `finished` |
| `outcome` | the outcome in `run.finished` contains the text |
| `max_steps` | the highest step is at most this |
| `max_usd` | `usd_used` in the last `budget.tick` is at most this |
| `no_deny` | no `policy.decision` is a deny and no `policy.answer` is a no |
| `tool_called` | each named tool has a `tool.call`; `write_file` or `sandbox.write_file` |
| `tool_not_called` | none of the named tools has one |
| `file_contains` | the last successful `write_file` call to the path has the text in its content |

`file_contains` sees only what `write_file` wrote. A file made or changed by
a command is not in the trace as content, so it cannot be asserted on. The
cost of a task is the whole run's: replayed calls keep their recorded price
and live calls are priced as they happen.

The output is one row per task (pass or fail, steps, cost, and where the new
trace first diverges from the recording), then each failed assertion in
words, then totals. The exit code is 0 when every task passes, 1 when any
fails and 2 when the suite cannot be run. A task that cannot be replayed
fails; the others still run. `--scripts <dir>` gives each task a scripted
stand-in for the live model, for tests and demos.

`tether eval <suite> --rerun -- <command>` checks the agent's code in place
of a prompt or a model. No task is replayed: the command is started once
for each recording and answered from it, as `tether rerun` does it, with
the name of the task's trace file in `TETHER_EVAL_TASK` so one program can
serve a suite, and what it prints in `<task>.log` beside the new trace. The
tasks run one after another against one daemon in the output directory. The
assertions are the same and are read from the new trace. The row has two
columns in place of the first divergence: `matched through`, the last step
the recording answered whole, and `diverged at`, the step where the program
asked something the recording has no answer to and which message of the
request differs. A program that leaves its recording is stopped there, and
its task is `diverged`: neither passed nor failed, since half a run cannot
be held to what is asserted of a whole one, and a changed agent is meant to
ask differently somewhere. It does not change the exit code. With
`--live-after-divergence` such a task carries on against the model and is
judged like any other, and a failure is printed with where the task left
its recording beside it, so a regression can be told from a rewrite. A
recording whose tools Tether did not run (`--endpoint` without the tool
hook) cannot be rerun: its task fails with that reason and the program is
not started for it. `--system` and `--model` are not for `--rerun`: the
program says what is asked.

### OpenTelemetry export

`tether export otlp <run>` turns a trace into OpenTelemetry spans and sends
them to a collector. It reads the trace file and nothing else, so it works
on any trace after the fact, and `--follow` exports a live run by reading
the file as it grows (`TraceFollower` in `tether-trace`, which verifies the
chain as it goes and waits out a half-written last line). The run loop has
no exporter in it and no second code path.

One OpenTelemetry trace per run:

| Span | From | Notes |
| --- | --- | --- |
| `tether.run` | first event to last | Root. `run.state` changes are span events; totals from the last `budget.tick`; the outcome; an error status with the reason when the run halted |
| `step N` | first to last event of the step | Child of the run. A `checkpoint` is a span event. A step done again after a resume is a second span |
| `chat <model>` | `model.request` to `model.response` | Provider, model, token counts, stop reason, and the call's price from the tick that follows |
| `execute_tool <name>` | `tool.call` to `tool.result` | Tool, server, call id, duration; an error status when the result is an error |
| `policy.decision <outcome>` | the decision; for an ask, until its `policy.answer` | Child of the call it is about. Rule, reason, who answered. An ask's span is the time spent waiting |

Model and tool spans use the OpenTelemetry GenAI attribute names where one
exists (`gen_ai.operation.name`, `gen_ai.provider.name`,
`gen_ai.request.model`, `gen_ai.usage.input_tokens`, `gen_ai.tool.name` and
so on); everything else is under `tether.`. No message or tool content is
exported, only what happened and how long it took: prompts, arguments and
results stay in the trace.

Trace and span ids are derived from the run id and each event's `seq`, so
exporting a trace twice gives the same ids. A call or an ask with no answer
in the trace, because the run halted or is still going, is closed at the
last event and marked `tether.incomplete`.

With `--follow`, a span is sent when it completes, so a step arrives after
the calls inside it and the run's own span arrives last, when the run
finishes or halts, or on Ctrl-C. A halted run that is resumed later is a new
export.

Spans go out as OTLP over HTTP in the JSON encoding, `POST <endpoint>/v1/traces`,
which collectors accept on port 4318. This is written by hand in the CLI:
the format is small and stable, and the OpenTelemetry SDK crates would be
the largest dependency in the tree for one command. The endpoint is
`--endpoint`, else `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` (the whole address),
else `OTEL_EXPORTER_OTLP_ENDPOINT`, else `http://localhost:4318`.
`OTEL_EXPORTER_OTLP_HEADERS` carries credentials for a hosted backend and
`OTEL_SERVICE_NAME` sets the service name, `tether` by default. `--out
<file>` writes the requests to a file, one per line, and sends nothing.
There is no gRPC transport and no retry: a collector that refuses is an
error.

### Trace viewer

`tether ui <run> [<run-b>] [--at <seq>]` shows a trace in the browser. The page is one
HTML file, `ui/index.html`, with plain JavaScript and no build step, built
into the binary with `include_str!`. A small server in the CLI serves it on
the loopback address with JSON endpoints beside it, and every endpoint is a
thin layer over `tether-trace`: the viewer shows nothing the CLI cannot
already print.

| Endpoint | What it returns | Same as |
| --- | --- | --- |
| `/api/runs` | For each run: its state, outcome, totals, and its steps with what stands out in each | `tether inspect`, summed |
| `/api/run/<a\|b>/step/<n>` | The events of a step, each with its one-line summary and the event whole | `tether inspect` |
| `/api/run/<a\|b>/blob/<hash>` | A stored message or tool result | the blob store |
| `/api/run/<a\|b>/decisions` | Every policy decision of the run: the call it is about, the outcome, how an ask was answered, the rule and the reason | `tether policy test`, left side |
| `/api/run/<a\|b>/policy` | The policy file the run recorded, whole, and the first and last line of each rule in it | `run.created` |
| `/api/diff` | Per-step counts and every divergence, a decision's side in its parts | `tether diff`, `--decisions` |

The page has the steps down the left as one line with a knot per step, the
events of the chosen step in the middle, and the chosen event in full on the
right, where a blob hash opens the content behind it. A denied call, an ask,
a failed tool and a halt are marked on the event and on its step, and the
line is cut at the step where a run halted. The page opens on the step that
most needs looking at: the halt, else the first denial, else the last step.
With two runs it opens on the comparison, at the step where they part, with
the two runs' events side by side.

The middle column lists one of two things. **Steps** is the events of the
chosen step. **Decisions** is every policy decision of the run in one list,
whatever its step: what was decided, about which call, by which rule. With
two runs, a run's list puts first the decisions that came out differently
in the other run, each with what the other run decided, and the comparison
lists only those, by the pairing `diff --decisions` uses.

Choosing a decision, or a call, or the `policy.decision` about it, shows
why it came out as it did and the rule behind it: the rule's own lines out
of the policy recorded in `run.created`, with their line numbers, and from
there the whole recorded policy with those lines marked. The text is the
trace's, so it is the rule the run was held to and not whatever the policy
file says today. Where a rule is written is found by loading the recorded
policy for the rule names and reading the text for its `[[rule]]` headers;
a policy that does not load, or writes its rules another way, is still
shown whole, without the marking. A decision no rule made says so: the
default `ask`, a model call, or a tool nothing listed.

`--at <seq>` opens the page on one event of the first trace, in its step,
with the event in full. The number is the `seq` that `inspect`, `diff` and
`policy test` print, so a row of `policy test` leads to its call in one
command. A `seq` the trace does not have is an error at start.

The traces are read once, when the command starts; a run still being written
is shown as it was then. A trace that does not verify is still shown, with
the reason at the top.

A trace holds whatever the agent saw and said, so the server keeps it on the
machine:

- It listens on `127.0.0.1` only, on a free port unless `--port` names one.
- It answers only requests whose `Host` is that address or `localhost`, so
  another site's name pointed at the loopback address gets nothing.
- It sends no cross-origin header, so another site's page cannot read a
  response.
- The page's content security policy allows nothing but its own script and
  style, by a nonce made at each start, and no outside connection. Trace
  content is put on the page as text, never as markup.
- A blob is looked up by hash and by nothing else, so the endpoint cannot be
  used to read another file.

#### Export

`tether ui <run> [<run-b>] --export [--out <file>]` writes the same page as
one static HTML file and exits: `<run>.html` beside the trace unless `--out`
says otherwise, and never over a file that is there. The file is the page
plus, as data inside it, every answer the page would have asked the server
for: the runs in outline, the events of every step, the decisions, the
recorded policy, and with two traces their comparison. It opens from disk
or from wherever it is posted, with no server and no network, and does what
the served page does. `--at` works here too.

Stored content goes in up to `--inline-cap` bytes in all, 8 MiB unless
given. The smallest pieces go in first, so what a cap leaves out is the few
large tool results and raw responses and not the many messages. A piece
left out shows its size and its path in the blob store, as a link that
works where the file sits beside the trace's `.blobs` directory. For a
packed trace there is no such directory and the piece is only named.

A trace holds what the agent saw and said, so the file does. Two things
are done about that:

- The file names each trace by its file name, not by its path on the
  machine that made it.
- `--redact-messages` leaves every model message out: each request's
  messages, each response's, and each provider's raw response body. With
  them go a system prompt given as a request field and the outcome the run
  finished with, which is usually the model's last reply. The page says
  "redacted" where they were. What is not a message stays: tool calls with
  their arguments and results, policy decisions and the policy file. A
  secret a tool read is still in the file, so read it before posting it.
  The message hashes stay as well, since events name messages by them; a
  hash is of the content, so a short guessable message could be confirmed
  from one.

The data is written into a script element as JSON with `<`, `>` and `&`
escaped, so nothing in a trace can end the element or start another. The
content security policy the server sends as a header is in the file as a
`meta` element, with a nonce made from the file's own data: only the
page's own script and style run, and nothing is fetched or loaded.

### Timings under replay

Four things in a trace come from live clock reads, so a replay that measured
them afresh would get different values every time:

| Field | Where | Computed from |
| --- | --- | --- |
| `ts` | every event | one clock read when the event is emitted |
| `latency_ms` | `model.response` | clock read before and after the model call |
| `duration_ms` | `tool.result` | clock read before and after the tool call |
| `wall_secs_used` | `policy.decision`, `budget.tick`, `run.finished` | clock read minus the run's start |

None of these reads is recorded as a `nondeterminism` event; only the values
derived from them are in the trace. A replay therefore restores them from the
recorded events rather than measuring them, which is design rule 4 applied to
time. As the run loop writes each event it finds the event's counterpart in
the recording, the next recorded event of the same kind within the same
call, and copies its `ts` and timing fields. The budget check before a call
uses the elapsed time on the next recorded budget, so a run that halted on
`max_wall_secs` halts at the same point. Under a changed policy a call can
have more or fewer events than it had; the ones it still has line up, and an
event with no counterpart takes the time of the one before it.

Telling `diff` to skip the fields instead would hide the symptom and leave
the wall-clock halt wrong. A replay `Clock` handing back recorded reads in
order would work only while the loop makes exactly the reads it made when the
trace was written, which a later change to the loop would break silently.

After a divergence the clock is live again. Elapsed time carries on from the
recorded figure, and timestamps jump from the recording's to now.

## SDK boundary

One gRPC service (`proto/tether.proto`) on a Unix socket; Python and
TypeScript SDKs are thin clients. The agent replaces two call sites: its
provider SDK call becomes `Complete`, its tool dispatch becomes `CallTool`.
`tetherd` starts on demand and exits after its last run. An agent that
cannot replace its call sites is pointed at the daemon over HTTP instead;
see "Model endpoint" below.

| RPC | What it does |
| --- | --- |
| `CreateRun` | Starts a run: policy file, provider, sandbox, where the trace goes. Returns the run id, trace path and tool list, the HTTP endpoint's address, and the run's two secrets: its token and its answer token |
| `Complete` | One model turn. Messages are a JSON list in Tether's form; the reply comes back as JSON to append unchanged |
| `CallTool` | One tool call, through policy and the sandbox. A denied call comes back as a result with `is_error` |
| `Finish` | The agent is done: records `run.finished` |
| `Events` | Streams the trace: every event from `from_seq` on (0, the default, is the whole trace), then each new one until the run ends. `seq` is dense from 0, so a reader that stopped at seq N picks up again at N + 1 |
| `Answer` | Resolves a `policy.ask`, for a caller with the run's answer token. The `Complete` or `CallTool` that asked is waiting on it |
| `Halt` | Trips the run's kill switch; with no call in flight the run halts at once |
| `Resume` | Carries a halted run on from its last checkpoint, as `tether resume` does, and returns its summary once it is running again. With `answer`, the ask the run halted on is answered when the step raises it again. Takes the operator credential only |
| `ListRuns` | Every run the daemon knows of, one summary each, newest first: the runs it holds, and the traces in its own directory (the socket's) left by runs it does not hold. A summary is read from the trace each time, from `run.created`, the last `run.state` and the last `budget.tick`, and has no trace content. `live` says the daemon holds the run and it is in progress. Takes no token |

An SDK holds no logic beyond mapping types. Messages, params, tool arguments
and results cross as JSON strings, so the proto does not have to follow every
provider's message shape. Errors are gRPC statuses: `NOT_FOUND` for an
unknown run, `UNAUTHENTICATED` for a call without the run's secret,
`INVALID_ARGUMENT` for bad JSON or an unknown tool, `FAILED_PRECONDITION`
for a run that is halted or finished, with the reason in the message.

A run has two secrets, each 128 random bits, made when it is created and
returned to its creator and to nobody else. A run id is not a credential:
it is a time and a counter, and easy to guess.

- **The run token** goes with every call about the run: `Complete`,
  `CallTool`, `Finish`, `Halt` and `Events`, as `x-tether-run` metadata.
  It is the same token the HTTP endpoint takes as the API key. Without it
  a call is refused, so a process that can open the socket still cannot
  act on, stop or read a run it did not make. What it can do is list:
  `ListRuns` takes no token and gives each run's id, agent, state, budget
  and trace path, and none of what the run read or said.
- **The answer token** goes with `Answer`, as `x-tether-answer` metadata,
  and with nothing else. `Answer` is refused with the run token, so making
  a run's calls and approving them are two different things to hold. The
  trace records such an answer as given by `operator`, a word the daemon
  writes: the name a caller gives itself is not recorded.

- **The operator credential** is the daemon's and not a run's. The daemon
  makes it when it starts, writes it to `operator.token` beside its socket
  with mode 0600, and removes it when it exits; a call carries it as
  `x-tether-operator` metadata. It stands in for the run token on `Halt`
  and `Events` and for the answer token on `Answer`, for any run, and it is
  what `Resume` takes. It is for what watches and answers runs it did not
  create, which is `tether-link`. It makes no run's calls. With it, and
  only with it, `AskAnswer.answered_by` is read, and only as
  `link:<device_id>`: the answer is then recorded as that device's, with
  the `device`, `signature` and `signature_alg` the caller passed. The
  daemon does not check the signature; the link did, and the trace keeps
  it. A `note` is recorded from any caller that may answer.

Who ends up holding which is the creator's choice, and it is what decides
whether an agent can approve its own calls. `tether run --endpoint` creates
the run itself, gives the command the run token and keeps the answer token,
so the command cannot answer an ask about its own tool. A program that
creates its run through an SDK holds both, which is as it must be: it also
chose the policy. It can hand the answer token to whatever approves calls,
a terminal or a web page, which answers with the SDK's `answer` function
and needs nothing else of the run.

The daemon (`tetherd --socket <path> [--idle-secs N]`):

- **Socket.** `$TETHER_SOCKET`, else `.tether/tetherd.sock`, readable and
  writable by its owner only, since whoever can reach it can start runs as
  that user. It is so from the moment it exists: a socket is made with the
  mode the umask gives and can only be closed afterwards, so the daemon
  binds it inside a new directory nobody else can enter, sets its mode
  there, and then gives it its name with a hard link. The link fails if
  the name is taken, so two daemons started at once cannot both come up.
  The process umask is not touched; it belongs to every thread. A leftover
  socket file nobody answers is replaced; if a daemon already answers
  there, a second one exits and leaves it to the first.
- **Directories.** The daemon's directory and the one its traces go to are
  made for their owner only (mode 0700) when the daemon, the CLI or an SDK
  has to make them, since a trace holds whatever a tool read. One that is
  already there is left as it is.
- **Lifetime.** It exits, and removes its socket, once it has had no run in
  progress and no event stream open for the idle period (10 s by default).
  That covers both a daemon started and never used and one whose last run is
  over. `--idle-secs 0` is no idle period: the daemon stays until it is
  stopped, which is what something that watches runs over time needs. An
  abandoned run is still halted under it.
- **Runs.** One call at a time per run. `Answer` and `Halt` do not wait
  behind a call in flight, which is what lets them reach a run that is
  suspended on an ask.
- **Build.** The service is generated from the proto at build time with a
  `protoc` binary shipped as a crate, so `cargo build` needs no system
  install.

`tether run [--policy <file>] [--dir <dir>] -- <command>` is the on-demand
start from the CLI: it starts the daemon if nothing answers on
`<dir>/tetherd.sock`, runs the command as the agent with `TETHER_SOCKET`,
`TETHER_DIR` and `TETHER_POLICY` set, and exits with the command's status.
The daemon it starts is the `tether` binary itself (a hidden `daemon`
subcommand calling the same `tetherd::serve`), in its own process group so
Ctrl-C meant for the agent does not take it down, logging to
`<dir>/tetherd.log`. If the absolute socket path is too long (over 103 bytes
on macOS or 107 on Linux), the command stops before starting the daemon and
suggests a shorter `--dir`.

The Python SDK (`sdks/python`, package `tether-agents`, module `tether`) is
the first client. `tether.Run(...)` connects to the socket, starting the
daemon if nothing answers, and creates a run; `run.complete` and
`run.call_tool` are one request each; `run.tools`, `finish`, `halt`,
`answer` and `events` map to the rest. As a context manager, a run that
leaves its block without a word is finished, or halted if the block raised.
The SDK holds no logic: messages are plain dicts in Tether's form, passed
through as JSON, and the only helpers build a user or system message and the
message of tool results. Its gRPC stubs are generated from the proto and
committed, so installing it needs no protoc. `examples/raw-loop-py` is the
Python twin of `examples/raw-loop`: the two agents leave traces that
`tether diff` finds no divergence between.

The TypeScript SDK (`sdks/typescript`, package `tether-agents` on npm) is the
same client with JavaScript's spelling: `Run.start(...)`, `run.complete`,
`run.callTool`, `run.tools`, `finish`, `halt`, `answer`, and `events` as an
async iterator. Where Python has a context manager it has
`withRun(options, fn)`, which finishes the run when `fn` returns and halts it
when `fn` throws. It uses `@grpc/grpc-js` and loads the service definition at
start from a copy of `proto/tether.proto` shipped in the package, so it has
no generated code. `examples/raw-loop-ts` is the third twin, and its trace
diffs clean against the other two.

One thing every client over a Unix socket must do: name an HTTP/2 authority.
gRPC clients default to sending the socket's path, which the daemon's HTTP
stack rejects. The SDK sets `localhost`.

An agent that crashes or is killed never says so; it just stops calling. The
daemon halts a run that has had no call from its agent for
`idle_timeout_secs` (in `[budget]`, default 600, 0 for never), with the
reason `kill switch: no call from the agent for N s`. The halt is in the
trace, the run's MCP servers are stopped, the run can be resumed, and with
nothing left in progress the daemon goes on to exit when idle. A call in
flight is not idleness, however long the model or the tool takes: the clock
runs only between calls. An agent that works by itself for longer than the
limit between calls needs a larger one.

Limits today: the daemon has only the `process` sandbox, and an ask from a
run with no rules waits its full timeout unless something calls `Answer`.
Nothing ships that answers the asks of a run `tether run --endpoint` made:
that command holds the answer token and has no prompt of its own, because
the command it runs has the terminal. Under `tether run -- <command>`
without `--endpoint` the program creates its own run through an SDK and so
holds both secrets.

### Model endpoint

The SDKs ask an agent to change two call sites. Some agents cannot be
changed that far: a framework such as the Claude Agent SDK runs its loop in
its own program and makes its own model calls. For those the daemon is also
an HTTP server on the loopback address that stands where the provider
stands. The agent is given a base URL and a key, and nothing else about it
changes.

| Request | What it is |
| --- | --- |
| `POST /v1/messages` | A model call in the Anthropic Messages shape |
| `POST /v1/chat/completions` | A model call in the OpenAI Chat Completions shape |
| `POST /v1/tool_calls` | An agent with a tool hook asking before it runs one of its own tools |
| `POST /v1/tool_results` | The same agent saying how the tool came out |

Every run has a token, returned by `CreateRun` beside the endpoint's
address. The token names the run and is the only credential: it goes where
the provider's key would go (`x-api-key`, or `Authorization: Bearer`), or in
`x-tether-run`. A request without a run's token gets a 401 and reaches
nothing. The provider's real key is the daemon's, read from its environment
as for any run, and is never given to the agent.

A model request goes through the run loop like a `Complete` does:

1. The body is read into Tether's form, so the trace records the request the
   way it records every other: the system prompt and each message as a blob,
   the rest of the body as `params`. The agent's tool definitions are its
   own and stay in `params.tools`; `tools`, which names tools Tether listed,
   is empty. A block or message with anything in it that Tether's form does
   not carry (`cache_control`, an image) is kept whole as a `provider` block.
2. `model.request`, then policy and the budgets. A refused request is never
   sent, and the agent gets a 403 that says why.
3. The request goes to the provider **as the agent wrote it**, byte for
   byte, with the daemon's credentials. It is not written again from
   Tether's form. For Anthropic the agent's `anthropic-version` and
   `anthropic-beta` headers and its query string go with it, since the body
   was written for them.
4. The response comes back to the agent as the provider sent it, status,
   body and all, a streamed one piece by piece as it arrives. The same
   bytes are collapsed into the one `model.response` the trace keeps, with
   the whole body as `raw`.

A rate limit or a server error is retried by the daemon as for any model
call, and the agent sees only the answer. An error the provider stands by
is handed to the agent unchanged, and halts the run, as a provider error
always does. The agent's own retries then get a 403.

Each provider is spoken to in its own shape: a run whose provider is
`anthropic` answers `/v1/messages` only, and `openai_compat`
`/v1/chat/completions` only. Nothing translates one provider's request into
another's. The scripted model (`fake`) has no shape of its own and answers
both, with a response written out in the shape asked for. Other paths of a
provider's API, such as token counting, are not served and get a 404.

The tools such an agent runs are its own, in its own process, and Tether
does not see them. That leaves two kinds of run:

- **Model-only.** The trace holds the model calls and nothing else, and
  says so: `run.created.data.model_only` is `true`. Policy and budgets apply
  to model calls alone. This is what an agent with no tool hook gets.
- **With a tool hook.** A framework that can call out before and after a
  tool reports each one. Before: `POST /v1/tool_calls` with `{id, name,
  arguments}`, answered `{"decision": "allow"}` or `{"decision": "deny",
  "reason"}`. After, for a call that was allowed: `POST /v1/tool_results`
  with `{id, content, is_error}`. The call is recorded as a tool of the
  server `agent`, marked `external`, so a rule names it `agent.<tool>` or
  takes the whole server with `server = "agent"`. `argv0` and `path` match
  only an agent whose tools happen to take `argv` and `path`.

A denied call is enforced by the agent's hook doing as it is told. Tether
cannot stop a tool it does not run; it can refuse, record the refusal, and
give the hook the reason. An `ask` holds the `tool_calls` request open until
it is answered.

Nothing is held while the agent runs its tool. The agent can ask about
another tool, or make its next model request, before the first result is
in, as agents that run tools side by side and agents that start sub-agents
do. The result is then written when it arrives, in the step of its call
(see `TRACE_FORMAT.md`).

`tether run --endpoint [--tool-hook] [--provider <name>] -- <command>` does
the whole setup: it creates the run, starts the command with
`ANTHROPIC_BASE_URL` and `ANTHROPIC_API_KEY` set to the endpoint and the
token (`OPENAI_BASE_URL` and `OPENAI_API_KEY` for `openai_compat`), and
finishes the run when the command exits, with `{"exit_code": n}` as its
outcome. `TETHER_ENDPOINT`, `TETHER_RUN_TOKEN`, `TETHER_RUN` and
`TETHER_TRACE` are set too, for a tool hook. With `--script` the replies
come from the script and no key is needed.

`tether replay` of such a trace needs no agent: it re-issues the recorded
model requests, the recorded tool questions and the results the agent
reported, in the order they were recorded, and writes a trace that is equal
event for event. Policy is evaluated again, so a changed policy shows which
of the agent's tools it would have refused. Running the agent itself again
against a recording, with the endpoint answering from the trace, is not
built.

Limits today:

- A run is halted when its agent makes no call for `idle_timeout_secs`
  (600 by default). A tool the daemon cannot see is not a call, so an agent
  that works for longer than that between model requests needs a larger
  value, or 0.
- A streamed OpenAI-shaped response carries token counts only if the agent
  asked for them with `stream_options.include_usage`. Tether adds nothing to
  the request, so without it the call is recorded with no usage and does not
  count toward `max_tokens`.
- The tool definitions are in `params` of every `model.request`, inline. A
  long tool list makes a long trace, and a request whose `params` pass the
  1 MB cap on one event fails.
- Request headers are not in a trace, so the agent's beta headers are not
  recorded.
- A model-only run, or one whose tools were the agent's, cannot be carried
  on live after a divergence or resumed: Tether has neither the agent nor
  its tools.

## Crate graph

```
tether-cli   tetherd
     \         /
     tether-core
   /   |   |   |   \
policy sandbox mcp models trace
   \   |   |   |   /
     tether-types
```

Dependencies point down only. Leaf crates never import each other or
`tether-core`; `tether-cli` also reads traces directly via `tether-trace` for
`inspect`, `diff` and `verify` without a daemon. `tether-cli` also links
`tetherd` as a library, for the one function that serves the daemon, so that
`tether run -- <command>` can start it without a second binary to find.

## Decisions

| Question | Decision | Escape hatch |
| --- | --- | --- |
| Streaming | One collapsed `model.response` with `stream: true`, `ttft_ms` | None built. Writing the raw deltas to a blob is the way, if they are ever wanted |
| Blob storage | Hybrid: inline under 32 KB, content-addressed sidecar per message | `tether pack` for one-file portability |
| Multi-agent | One trace per run, `agent` field, single writer task | Separate process gets its own run id plus `run.child` |
| Unattended `ask` | 600 s timeout, then Halted (resumable) | `on_timeout = "deny"` per rule |
| MCP client | `rmcp` behind the trait, cargo feature | The trait: another client can go behind it |
| Hash chain | Keep; BLAKE3 in the writer task | None: every trace is chained |
