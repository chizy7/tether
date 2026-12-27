# Renders docs/media/steers.gif. From the repo root:
#
#   cargo build -p tether-cli -p tetherd
#   pip install -e sdks/python
#   vhs examples/steers/demo.tape
#
# It needs tmux, for the two panes: the agent above, the operator below.
#
# Everything in it is done from the terminal, with the daemon's operator
# credential. A paired phone does the same three things through
# `tether-link`, signed by the device; this recording does not show one.

Output docs/media/steers.gif
Set Shell bash
Set FontSize 14
Set Width 1500
Set Height 900
Set TypingSpeed 30ms

# Off camera: put the built binaries on PATH and this checkout's SDK first
# for Python, drop any API key (none is used), start from a clean example,
# and open two panes with the upper one in focus.
Hide
Type "unset ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN && export PATH=$PWD/target/debug:$PATH PYTHONPATH=$PWD/sdks/python/src PS1='$ ' && cd examples/steers && rm -rf .tether"
Enter
Type "tmux -L tether-demo -f /dev/null new-session -d -x 170 -y 46 'bash --norc --noprofile'"
Enter
Type "tmux -L tether-demo set -g status off"
Enter
Type "tmux -L tether-demo split-window -v -l 34 'bash --norc --noprofile'"
Enter
Type "tmux -L tether-demo select-pane -t 0 && tmux -L tether-demo attach"
Enter
Sleep 1s
Show

# Above: a run that would halt at its fourth step. $0.10 a reply, $0.35
# to spend, six seconds between steps.
Type "python agent.py --pace 6"
Enter
Sleep 2s

# Below: the operator.
Ctrl+B
Type "o"
Type "RUN=$(basename .tether/run_*.jsonl .jsonl)"
Enter
Sleep 4s
Type `tether steer $RUN "Say what each change is for." --dir .tether`
Enter
Sleep 6s
Type `tether budget amend $RUN --max-usd 1 --note "nearly there" --dir .tether`
Enter
Sleep 24s

# What the trace has of the two.
Type "tether inspect .tether/$RUN.jsonl | grep -A4 'tether\.' | cut -c1-150"
Enter
Sleep 8s

# The same run again from step 3, under half the budget.
Type "clear"
Enter
Type `tether fork .tether/$RUN.jsonl --at 3 --policy half.toml --script rest.json --note "would half have done?"`
Enter
Sleep 5s
Type "FORK=$(ls -t .tether/*.jsonl | head -1)"
Enter
Type "tether inspect $FORK | head -1 | cut -c1-150"
Enter
Sleep 4s
Type "tether diff .tether/$RUN.jsonl $FORK"
Enter
Sleep 10s

Hide
Type "tmux -L tether-demo kill-server"
Enter
