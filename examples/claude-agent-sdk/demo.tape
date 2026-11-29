# Renders docs/media/agent-sdk.gif. From the repo root, with the example's
# requirements installed in the Python on PATH:
#
#   cargo build -p tether-cli
#   pip install -r examples/claude-agent-sdk/requirements.txt
#   vhs examples/claude-agent-sdk/demo.tape
#
# The model is scripted, so it needs no key and makes no model call.

Output docs/media/agent-sdk.gif
Set FontSize 14
Set Width 1400
Set Height 460

# Off camera: put the built binary on PATH, and run a copy of the example
# in /tmp/tether-demo, so the paths on screen are not the recorder's own.
# The Agent SDK gets a home directory of its own as well, so that nothing
# of the recorder's Claude Code settings is read or shown.
Hide
Type "export PATH=$PWD/target/debug:$PATH HOME=$(mktemp -d) && mkdir -p /tmp/tether-demo && cp -R examples/claude-agent-sdk/. /tmp/tether-demo/"
Enter
Type "cd /tmp/tether-demo && rm -rf .tether workspace && clear"
Enter
Show

Type "# An ordinary Claude Agent SDK program, started under Tether."
Enter
Type "tether run --endpoint --tool-hook --policy tether.toml --script script.json -- python agent.py"
Enter
Sleep 14s
Type "tether inspect .tether/run_*_0.jsonl | grep -B1 -A1 'rule no-shell'"
Enter
Sleep 7s
Type "clear"
Enter
Type "# What would another policy have decided? Nothing runs."
Enter
Type "tether policy test .tether/run_*_0.jsonl --policy looser.toml"
Enter
Sleep 9s
Type "clear"
Enter
Type "# The whole run again: no key, no network, no agent."
Enter
Type "tether replay .tether/run_*_0.jsonl"
Enter
Sleep 5s
Type "tether diff .tether/run_*_0.jsonl .tether/run_*.replay.jsonl | tail -1"
Enter
Sleep 6s
