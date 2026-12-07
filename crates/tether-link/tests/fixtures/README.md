# Fixtures

Three recorded traces, each a run of the example of the same name, and the
summaries `tests/summaries.rs` expects from them.

| Fixture | Recorded with | Model |
| --- | --- | --- |
| `refuses.jsonl` | `tether run --script script.json --policy tether.toml` in `examples/refuses` | scripted |
| `mcp-filesystem.jsonl` | `python agent.py --model anthropic` in `examples/mcp-filesystem`, the run in that example's GIF | real, so it has real costs |
| `claude-agent-sdk.jsonl` | `tether run --endpoint --tool-hook --policy tether.toml --script script.json -- python agent.py` in `examples/claude-agent-sdk` | scripted |

Each `<name>.blobs/` holds only the blobs a summary reads: the model's reply
for each step. The requests' messages and the raw provider bodies are left
out, so `tether verify` on a fixture reports missing blobs.

`claude-agent-sdk.jsonl` is not the trace byte for byte. In its three
`model.request` events, `params.tools` is emptied and `params.metadata` is
removed: the Agent SDK sends its whole tool catalogue (36 KB a request) and
an id for the machine it ran on, and neither belongs in this repository. Its
hash chain therefore does not verify. Nothing a summary reads was touched.
The other two are exactly as recorded and their hash chains are intact.

Do not regenerate these to make a test pass. A summary that changes for the
same trace is a change in what the phone shows, and the test is there to
say so.
