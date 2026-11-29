"""All of Tether there is in this agent: its tool hooks.

Before each tool the agent asks Tether, and does not run a tool Tether
refuses. After each it says how the tool came out. The model calls need
nothing here: `tether run --endpoint` points the SDK at Tether by its
environment, and they are recorded on their way through.
"""

import json
import os
import urllib.request

from claude_agent_sdk import HookMatcher


def _post(path: str, body: dict) -> dict:
    headers = {"content-type": "application/json", "x-tether-run": os.environ["TETHER_RUN_TOKEN"]}
    request = urllib.request.Request(
        os.environ["TETHER_ENDPOINT"] + path, json.dumps(body).encode(), headers
    )
    with urllib.request.urlopen(request) as response:
        return json.load(response)


async def before(tool, _id, _context) -> dict:
    call = {"id": tool["tool_use_id"], "name": tool["tool_name"], "arguments": tool["tool_input"]}
    verdict = _post("/v1/tool_calls", call)
    if verdict["decision"] == "allow":
        return {}
    refusal = {"permissionDecision": "deny", "permissionDecisionReason": verdict["reason"]}
    return {"hookSpecificOutput": {"hookEventName": "PreToolUse", **refusal}}


async def after(tool, _id, _context) -> dict:
    failed = tool["hook_event_name"] == "PostToolUseFailure"
    content = tool["error"] if failed else tool["tool_response"]
    _post("/v1/tool_results", {"id": tool["tool_use_id"], "content": content, "is_error": failed})
    return {}


# A hook that cannot reach Tether blocks the tool: nothing runs unasked.
HOOKS = {
    "PreToolUse": [HookMatcher(hooks=[before], on_failure="block")],
    "PostToolUse": [HookMatcher(hooks=[after])],
    "PostToolUseFailure": [HookMatcher(hooks=[after])],
}
