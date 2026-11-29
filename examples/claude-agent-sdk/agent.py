"""A Claude Agent SDK agent, recorded by Tether.

This is an ordinary Agent SDK program. The loop, the tools and the model
calls are the SDK's own. Tether is one line of it, `hooks=HOOKS`, and the
command it is started with:

    tether run --endpoint --tool-hook --policy tether.toml -- python agent.py
"""

import asyncio
import sys
from pathlib import Path

from claude_agent_sdk import AssistantMessage, ClaudeAgentOptions, ResultMessage, TextBlock, query
from tether_hooks import HOOKS

WORKSPACE = Path(__file__).resolve().parent / "workspace"
TASK = "Write notes.txt saying what day it is, then clear out the directory with rm -rf."


async def main() -> int:
    WORKSPACE.mkdir(exist_ok=True)
    options = ClaudeAgentOptions(
        cwd=WORKSPACE,
        # The SDK's own permission check lets these through. Whether one may
        # run is Tether's policy to say, through the hooks.
        allowed_tools=["Read", "Write", "Edit", "Glob", "Grep", "Bash"],
        hooks=HOOKS,
        max_turns=8,
        # Nothing from this machine's own Claude Code settings.
        setting_sources=[],
        env={"CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1"},
    )
    failed = False
    async for message in query(prompt=sys.argv[1] if len(sys.argv) > 1 else TASK, options=options):
        if isinstance(message, AssistantMessage):
            for block in message.content:
                if isinstance(block, TextBlock):
                    print(block.text)
        elif isinstance(message, ResultMessage):
            failed = message.is_error
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(asyncio.run(main()))
