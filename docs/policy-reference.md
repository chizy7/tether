# Policy reference

`tether.toml` is one file with three kinds of table: `[budget]`, `[[rule]]`
and `[[mcp_server]]`. All are optional. A file with no rules asks a person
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

## `[[rule]]`

Evaluated top to bottom; the first rule whose `match` fits decides. No
rule fits: `ask`. The rule's `name` is recorded in `policy.decision.rule`.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `name` | string | `rule-N` | Unique; what the trace and `policy test` show |
| `match` | table | `{}` | Every key given must match. Empty matches everything |
| `action` | `allow` \| `deny` \| `ask` | required | |
| `reason` | string | none | Shown to the agent on `deny` and to the person on `ask` |
| `on_timeout` | `halt` \| `deny` | `halt` | Only with `action = "ask"`. What an unanswered ask becomes |

### `match` keys

Each takes one glob or a list of globs. `*` matches within one path
segment, `**` across segments, `?` one character.

| Key | Matched against | Example |
| --- | --- | --- |
| `tool` | The qualified name `<server>.<tool>`, whatever name the agent used | `"sandbox.exec"`, `"fs.read_*"`, `"agent.Bash"` |
| `server` | The id of the server that owns the tool | `"sandbox"`, `"fs"`, `"agent"` |
| `argv0` | The file name of `arguments.argv[0]`, so `rm`, `/bin/rm` and `./rm` are all `rm` | `["rm", "git", "curl"]` |
| `path` | `arguments.path` with `.` and `..` resolved | `"src/**"` |

The built-in server is `sandbox` with `exec`, `read_file`, `write_file` and
`list_dir`. A program under `tether run --endpoint --tool-hook` reports its
own tools under `agent`. External servers use their `id`; where one of
their tool names collides with a sandbox tool, the agent sees it as
`<id>.<tool>` and rules see the same.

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
| `id` | string | required | Letters, digits, `_`, `-`. Not `sandbox`. The prefix rules use |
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

## Where the policy is recorded

The whole file goes into `run.created.policy`. `tether resume --policy`
can change it from a checkpoint on; the change is recorded, and `policy
test`, `diff` and `ui` read the policy in force at each event. The MCP
servers a run has cannot be changed by a resume.
