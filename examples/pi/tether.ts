// All of Tether there is in this agent: one Pi extension.
//
// It sends Pi's model calls to Tether in place of the provider, and puts
// Tether in front of Pi's tools: before each tool Pi asks, and does not run
// one Tether refuses; after each it says how the tool came out.
// `tether run --endpoint --tool-hook` sets the two variables read here.
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

const endpoint = process.env.TETHER_ENDPOINT!;
const token = process.env.TETHER_RUN_TOKEN!;

async function post(path: string, body: unknown) {
  const response = await fetch(endpoint + path, {
    method: "POST",
    headers: { "content-type": "application/json", "x-tether-run": token },
    body: JSON.stringify(body),
  });
  if (!response.ok) throw new Error(`tether: ${response.status} ${await response.text()}`);
  return response.json();
}

export default function (pi: ExtensionAPI) {
  // The base URL change. The run's token is already Pi's API key.
  pi.registerProvider("anthropic", { baseUrl: endpoint });

  // An error here blocks the tool as well: nothing runs unasked.
  pi.on("tool_call", async (event) => {
    const call = { id: event.toolCallId, name: event.toolName, arguments: event.input };
    const verdict = await post("/v1/tool_calls", call);
    if (verdict.decision !== "allow") return { block: true, reason: verdict.reason };
  });

  pi.on("tool_result", async (event) => {
    const result = { id: event.toolCallId, content: event.content, is_error: event.isError };
    await post("/v1/tool_results", result);
  });
}
