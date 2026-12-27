"""Scripted Aelix peer. Each worker starts on the model that models.json names.

aelix-acp@2fca8d21 docs/studio-integration.md: an empty currentValue means that
native has no current model, and a peer without models offers no model option.
"""
import json
from pathlib import Path
import sys

state = Path(__file__).parent
worker = json.loads((state / "models.json").read_text(encoding="utf-8"))
model, offered = worker["current"], worker["offered"]


def send(frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)


def options():
    if not offered:
        return []
    return [{"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": model,
             "options": [{"value": value, "name": value} for value in offered]}]


for line in sys.stdin:
    frame = json.loads(line)
    method, params, rpc_id = frame.get("method"), frame.get("params", {}), frame.get("id")
    if method is None or rpc_id is None:
        continue
    if method == "initialize":
        send({"id": rpc_id, "result": {
            "protocolVersion": 1, "agentInfo": {"name": "aelix-acp", "version": "fixture"},
            "agentCapabilities": {"loadSession": True}}})
    elif method == "session/new":
        send({"id": rpc_id, "result": {"sessionId": "model-session", "configOptions": options()}})
    elif method == "session/load":
        send({"id": rpc_id, "result": {"configOptions": options()}})
    elif method == "session/set_config_option" and (state / "refuse-selection").exists():
        send({"id": rpc_id, "error": {"code": -32603, "message": "fixture selection failure"}})
    elif method == "session/set_config_option":
        model = params["value"]
        send({"id": rpc_id, "result": {"configOptions": options()}})
    elif method == "session/prompt":
        with (state / "prompts").open("a", encoding="utf-8") as prompts:
            prompts.write(json.dumps([model, params["prompt"][0]["text"]]) + "\n")
        replacement = state / "replacement.json"
        if replacement.exists():
            # This failure makes the Host resend the prompt to a new worker.
            replacement.replace(state / "models.json")
            send({"id": rpc_id, "error": {"code": -32603, "message": "fixture turn failure"}})
            continue
        send({"method": "session/update", "params": {"sessionId": params["sessionId"], "update": {
            "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Answered"}}}})
        send({"id": rpc_id, "result": {"stopReason": "end_turn"}})
    else:
        send({"id": rpc_id, "error": {"code": -32601, "message": "unexpected request"}})
