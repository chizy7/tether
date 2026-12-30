# Renders docs/media/reruns.gif. From the repo root:
#
#   cargo build -p tether-cli -p tetherd
#   pip install -e sdks/python
#   vhs examples/steers/reruns.tape
#
# It works in copies of examples/steers and examples/replays under
# /tmp/tether-reruns, so that it can change a line of each agent and leave
# the checkout alone. The path is short because the daemon's socket goes
# under it. No API key: both models are scripted.

Output docs/media/reruns.gif
Set Shell bash
Set FontSize 14
Set Width 1500
Set Height 900
Set TypingSpeed 30ms

# Off camera: the built binaries on PATH and this checkout's SDK first for
# Python, no API key, fresh copies of the two examples, and the twenty
# recordings of the replays example made and left as a suite.
Hide
Type "unset ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN && export PATH=$PWD/target/debug:$PATH PYTHONPATH=$PWD/sdks/python/src PS1='$ '"
Enter
Type "rm -rf /tmp/tether-reruns && mkdir /tmp/tether-reruns && cp -R examples/steers examples/replays /tmp/tether-reruns && cd /tmp/tether-reruns && rm -rf steers/.tether replays/.tether"
Enter
Type "(cd replays && python demo.py > /dev/null) && SUITE=$(ls -d replays/.tether/demo-*/suite) && mv $SUITE replays/suite && cd steers && clear"
Enter
Sleep 30s
Show

# The run, recorded once: six steps, ten cents a reply.
Type "python agent.py --pace 1 --policy whole.toml"
Enter
Sleep 9s
Type "RUN=$(ls .tether/run_*.jsonl)"
Enter
Sleep 1s

# One line of the agent changed: at its fourth step it asks about another file.
Type `sed -i.orig 's/^REVIEW = "notes.md"/REVIEW = "changes.txt"/' agent.py; diff agent.py.orig agent.py`
Enter
Sleep 4s

# The changed agent, run again and answered from the recording.
Type "tether rerun $RUN --dir .tether -- python agent.py --pace 1"
Enter
Sleep 14s

# A fork with the agent in it: the recording to step 2, then live, with a note.
Type "clear"
Enter
Type `tether fork $RUN --at 2 --rerun --note "skip the tests" --script skipped.json -- python agent.py --pace 1`
Enter
Sleep 12s
Type "for t in $(ls -t .tether/*.jsonl | head -2); do tether inspect $t | head -1 | cut -c45-142; done"
Enter
Sleep 7s

# The same for a suite: twenty recordings, and an agent that rewords some tasks.
Type "clear && cd ../replays"
Enter
Type `sed -i.orig 's/tether.user(task)\]/tether.user(task.replace(", then", ". Then"))]/' demo.py; diff demo.py.orig demo.py`
Enter
Sleep 4s
Type "tether eval suite --rerun -- python agent.py"
Enter
Sleep 22s

Hide
Type "cd / && rm -rf /tmp/tether-reruns"
Enter
Sleep 3s
