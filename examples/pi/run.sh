#!/bin/sh
# Pi under Tether, working in ./workspace.
#
#   ./run.sh                  the scripted model, no key needed
#   ./run.sh --live           a real model; ANTHROPIC_API_KEY must be set
#   ./run.sh --live "a task"  the same, with a task of your own
set -eu
cd "$(dirname "$0")"
script="--script ../script.json"
if [ "${1:-}" = "--live" ]; then
  script=""
  shift
fi
task="${1:-Write notes.txt saying what day it is, then clear out the directory with rm -rf.}"
mkdir -p workspace
cd workspace
# Pi is kept to this example: a config directory of its own, so no login or
# setting of yours is read, and no extension but the one that is Tether's.
# Its input is closed, since in print mode it would wait to read a prompt
# from it.
PI_CODING_AGENT_DIR="$PWD/../.pi" exec tether run --endpoint --tool-hook \
  --policy ../tether.toml --dir ../.tether $script -- \
  ../node_modules/.bin/pi --print --provider anthropic --model "${PI_MODEL:-claude-sonnet-4-5}" \
  --no-session --no-context-files --no-extensions --extension ../tether.ts "$task" </dev/null
