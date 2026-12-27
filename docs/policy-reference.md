# Policy reference

`tether.toml` is one file with four kinds of table: `[budget]`, `[[rule]]`,
`[[mcp_server]]` and `[[agent]]`. All are optional. A file with no rules asks a person
about every call. Unknown keys are errors, so a typo cannot silently turn a
rule into a catch-all. The file is recorded whole in the trace's first
event, so never write a secret in it; `${NAME}` in a header is filled from
the environment at run start.

Try a policy against a recorded run without running anything:

```sh
tether policy test <run>.jsonl --policy new.toml
```

## `[budget]`

Checked before every model call and tool call. A tripped budget halts the
run, resumably, with the budget named in the trace.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `max_tokens` | integer | none | Input plus output tokens over the run |
| `max_usd` | number ≥ 0 | none | Spend over the run, from the adapter's price table; local models cost nothing |
| `max_wall_secs` | integer | none | Seconds since the run started |
| `max_tool_calls` | integer | none | Tool calls that were allowed and dispatched |
| `ask_timeout_secs` | integer | 600 | How long an `ask` waits for a person before the run halts, or is denied if the rule says `on_timeout = "deny"` |
| `idle_timeout_secs` | integer | 600 | Under the daemon: seconds a run may go without a call from its agent before it is halted as abandoned. `0` turns this off |

The first four can be changed while a run is going, one at a time:

```sh
tether budget amend <run-id> --max-usd 40 --note "it is nearly there"
```

The change is recorded as a `budget.amend` event and holds from the run's
next call. It goes through the rules first, as the call
`tether.budget.amend` with the arguments `{field, to}`; see
[the `tether` server](#the-tether-server). An amend sets a limit and cannot
remove one. It is for a run that is going: a halted run is given other
limits with `tether resume --policy`, which replaces all four with the new
file's, so an amend made before it no longer applies. A resume without
`--policy` keeps the amends.

## `[[rule]]`

Evaluated top to bottom; the first rule whose `match` fits decides. No
rule fits: `ask`, but for a call on [the `tether` server](#the-tether-server).
The rule's `name` is recorded in `policy.decision.rule`.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `name` | string | `rule-N` | Unique; what the trace and `policy test` show |
| `match` | table | `{}` | Every key given must match. Empty matches everything |
| `action` | `allow` \| `deny` \| `ask` | required | |
| `reason` | string | none | Shown to the agent on `deny` and to the person on `ask` |
| `on_timeout` | `halt` \| `deny` | `halt` | Only with `action = "ask"`. What an unanswered ask becomes |

### `match` keys

Each takes one glob or a list of globs. In `argv0` and `path`, `*` matches
within one path segment, `**` across segments and `?` one character. In
`tool` and `server`, which are names and not paths, `*` and `?` match a `/`
as well, so `fs.*` covers every tool of `fs`.

| Key | Matched against | Example |
| --- | --- | --- |
| `tool` | The qualified name `<server>.<tool>`, whatever name the agent used | `"sandbox.exec"`, `"fs.read_*"`, `"agent.Bash"` |
| `server` | The id of the server that owns the tool | `"sandbox"`, `"fs"`, `"agent"` |
| `argv0` | The file name of `arguments.argv[0]`, so `rm`, `/bin/rm` and `./rm` are all `rm` | `["rm", "git", "curl"]` |
| `path` | `arguments.path` with `.` and `..` resolved | `"src/**"` |

The built-in server is `sandbox` with `exec`, `read_file`, `write_file` and
`list_dir`. A program under `tether run --endpoint --tool-hook` reports its
own tools under `agent`. External servers use their `id`. Where a server's
tool has the name of one already in the list, a sandbox tool's or an earlier
server's, the agent sees it as `<id>__<tool>`. Rules see `<id>.<tool>`
either way.

### The `tether` server

What the operator asks of a run that is going is put to the rules as a call
on a server named `tether`. It has three tools in 0.8. `budget.amend` has the
arguments `{field, to}`: `field` is the `[budget]` key and `to` the new
limit. `steer` has the argument `{text}`: a note posted for the run's agent
to read, which Tether hands to the agent when it asks and puts in no model
request. `launch` has the argument `{name}`: the [`[[agent]]`](#agent) table
a new run is being started from, put to that run's own policy before its
program is started. No agent can call any of them and they are in no tool
list; they are made by `tether budget amend`, `tether steer` and `tether
launch`, or by a paired phone, with the daemon's operator credential.

```toml
[[rule]]
name = "no-amends"
match = { tool = "tether.budget.amend" }
action = "deny"
reason = "this run keeps its budget"

[[rule]]
name = "no-notes"
match = { tool = "tether.steer" }
action = "deny"
reason = "nobody talks to this run while it works"
```

A rule matches a note by the call's name and not by what the note says:
`argv0` and `path` are the only arguments rules read, and a note has
neither. A refused note is recorded with its text, on the `tool.call`.

A rule with no `match`, or with `tool = "*"`, matches these calls like any
other, so a catch-all `deny` at the end of a file refuses amends, notes and
launches too. Where
no rule fits, a call on `tether` is allowed and not asked about: it comes
from the operator credential and never from the agent, so there is nobody
further to ask. An `ask` rule cannot hold an amend, a note or a launch for an answer
in 0.8. It refuses it, and the decision recorded is a `deny` whose reason starts
`ask_unsupported` and names the rule; write `allow` or `deny`.

A `deny` or an `ask` errs toward matching, and an `allow` toward not
matching:

- In `argv0` and `path`, a `deny` or an `ask` ignores letter case, since
  many filesystems do: `RM` and `SECRETS/` are caught. An `allow` matches as
  written.
- A `path` that climbs out with `..` matches every `deny` and `ask` that has
  a `path`, and no `allow`.
- A rule matches a command by its name. It does not see through `sh -c`,
  `env` or a renamed copy of the program, so a policy that has to hold
  allows narrowly and denies the rest.

```toml
[[rule]]
name = "write-src"
match = { tool = "sandbox.write_file", path = "src/**" }
action = "allow"

[[rule]]
name = "risky-commands"
match = { tool = "sandbox.exec", argv0 = ["rm", "git", "curl"] }
action = "ask"
on_timeout = "deny"

[[rule]]
name = "fs-read-only"
match = { server = "fs", tool = ["fs.read_*", "fs.list_*"] }
action = "allow"

[[rule]]
name = "fs-rest"
match = { server = "fs" }
action = "deny"
reason = "writes go through the sandbox"
```

## `[[mcp_server]]`

An external MCP server connected at run start. Its tools join the list
beside the sandbox's, and `tether tools --policy` shows the result without
a run.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `id` | string | required | Letters, digits, `_`, `-`. Not `sandbox` and not `tether`, which are Tether's own. The prefix rules use |
| `transport` | `stdio` \| `http` | required | |
| `command` | string | stdio: required | The program to start |
| `args` | list of strings | `[]` | stdio only |
| `env` | list of strings | `[]` | stdio only. Names of variables passed through from Tether's environment. `PATH` is always passed; nothing else is |
| `url` | string | http: required | Must start with `http://` or `https://` |
| `headers` | table | `{}` | http only. Values may use `${NAME}`, filled from the environment |
| `timeout_secs` | integer ≥ 1 | 60 | For the handshake and for each call. A call past it fails as a tool error |

```toml
[[mcp_server]]
id = "fs"
transport = "stdio"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "./workspace"]
env = ["HOME"]

[[mcp_server]]
id = "search"
transport = "http"
url = "http://127.0.0.1:8931/mcp"
headers = { Authorization = "Bearer ${SEARCH_TOKEN}" }
timeout_secs = 30
```

Every tool from an external server is `external`: on replay its recorded
result is returned and the server is not started. `replay` and `resume`
start a trace's recorded servers only with `--trust-recorded-servers`,
because a stdio server is a command to run and a trace can come from
anyone.

## `[[agent]]`

A program that can be launched by name: `tether launch <name>`, or a paired
phone. A table is `tether run --endpoint` with its flags written down, so
that a launch has nothing to say but which table and what to do. `tether
agents` lists the tables of a file.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `name` | string | required | What a launch asks for, and what the call `tether.launch` has as its `name`. At most 64 letters, digits, `_` and `-`; no two tables share one |
| `command` | string | required | The program. Found on `PATH` unless it has a `/` in it |
| `args` | list of strings | `[]` | Its arguments. Each is given to the program as written: there is no shell, so nothing is split, expanded or globbed |
| `cwd` | string | the file's directory | Where the program runs. Relative to the file's directory |
| `policy` | string | this file | The policy the run is held to. Relative to the file's directory |
| `provider` | `anthropic` \| `openai_compat` \| `fake` | `anthropic` | Where the program's model requests go on to, as `tether run --provider` |
| `script` | string | none | With `provider = "fake"`: the file of scripted replies. Relative to the file's directory |
| `reports_tools` | boolean | `false` | The program puts its tool calls through Tether, with an SDK or the tool hook. Without it the run is recorded as model-only, as `tether run --endpoint` without `--tool-hook` is |
| `steerable` | boolean | `false` | The program reads the notes posted to its run, so `tether steer` and a phone may post them |

```toml
[[agent]]
name = "fixer"
command = "python3"
args = ["agents/fixer.py", "--careful"]
policy = "policies/fixer.toml"
reports_tools = true

[[rule]]
name = "only-the-fixer"
match = { tool = "tether.launch" }
action = "deny"
reason = "nothing is launched under this policy"
```

**The command line is the file's.** A launch carries a name and a task and
nothing else. The task reaches the program in its environment, as
`TETHER_TASK`, and is put into no argument, so nothing a phone sends can
become part of a command. What the program does with its task is the
program's business and shows in its calls. The task itself is not recorded
by Tether: `run.created` has `launched_from` with the table's name, who
asked and the task's SHA-256.

**A launch goes through policy before anything starts.** The daemon makes
the run, held to the table's `policy`, and puts the call `tether.launch`
`{name}` to it. Allowed, and the program is started. Refused, and the run
is finished there with nothing started: its trace is `run.created`, the
call, the decision and a `run.state` whose reason starts `launch refused`.
As for every call on `tether`, no rule means allow and a rule that says
`ask` refuses. Writing the table is what makes a program launchable; a
`deny` on `tether.launch` in a table's policy is how to switch one off
without deleting it. In the example above `fixer` runs under its own
policy, so the `deny` in this file does not reach it.

**What the program is given.** Its own run, already made: `TETHER_RUN`,
`TETHER_RUN_TOKEN`, `TETHER_TRACE`, `TETHER_ENDPOINT`, and the provider's
base URL and key variables set to the daemon's endpoint and the run's
token, as `tether run --endpoint` sets them. A program that uses a Tether
SDK gets that same run from `Run()`, by `TETHER_ATTACH`, and makes no
second one. It is given none of the provider keys the daemon holds:
`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN` and `OPENAI_API_KEY` are the
run's token or absent. The rest of its environment is the daemon's. What
it prints goes to `<run>.log` beside the trace. The run finishes when the
program exits, with `{"exit_code": n}` as its outcome unless the program
finished it itself; a program still going five seconds after its run has
halted is stopped. A task is at most 32768 bytes.

A table is no part of how a call is decided, and a file means the same to
`tether run` with or without its tables. They are in the recorded policy
like the rest of the file, so an argument is no place for a secret.

## Where the policy is recorded

The whole file goes into `run.created.policy`. `tether resume --policy`
can change it from a checkpoint on; the change is recorded, and `policy
test`, `diff` and `ui` read the policy in force at each event. The MCP
servers a run has cannot be changed by a resume. A budget limit changed
with `tether budget amend` is not written back into the policy: it is a
`budget.amend` event, and the limit in force at an event is the last amend
of that limit before it, or the policy's.
