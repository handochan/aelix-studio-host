"""D16 peer for the host HTTP, card projection and stdio integration test."""
import json
from pathlib import Path
import secrets
import sys

root = Path(__file__).parent
tag = "aelix/manualApproval"
relay = "aelix/sessionRelay"
select = "_aelix/session/selections/set"
barrier = "_aelix/session/probe/barrier"
challenge = secrets.token_hex(32)
session = "saved"
pending = {}
legacy = (root / "legacy-id").exists()


def send(**frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)


def legacy_card(tool_id):
    send(method="session/request_permission", id=tool_id, params={
        "sessionId": session, "toolCall": {"toolCallId": tool_id, "rawInput": {"description": tool_id}},
        "options": [{"optionId": "normal", "name": "Normal", "kind": "allow_once"}]})


def card(outer, purpose, operation, result):
    rpc = "permission-" + secrets.token_hex(16)
    nonce = secrets.token_hex(32)
    pending[rpc] = (outer, result)
    send(method="session/request_permission", id=rpc, params={
        "sessionId": session, "_meta": {tag: {"bindingId": binding, "nonce": nonce,
                                              "purpose": purpose, "operation": operation}},
        "toolCall": {"toolCallId": "reused-tool-id", "title": "mcp__aionui-team__save",
                     "rawInput": {"server_name": "aionui-team", "description": purpose}},
        "options": [{"optionId": "allow-once", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "reject-once", "name": "Decline", "kind": "reject_once"}],
    })


for line in sys.stdin:
    req = json.loads(line)
    method, rpc, params = req.get("method"), req.get("id"), req.get("params", {})
    if method == "initialize":
        assert params["clientCapabilities"]["_meta"][tag] == {"version": 1}
        send(id=rpc, result={"protocolVersion": 1, "agentInfo": {"name": "aelix-acp", "version": "test"},
                             "agentCapabilities": {"loadSession": True, "_meta": {
                                 **({} if legacy else {tag: {"version": 1, "challenge": challenge}}),
                                 relay: {"version": 1, "requests": [select, barrier], "notifications": []}}}})
    elif method == "session/load" and legacy:
        binding = params["_meta"][relay]["bindingId"]
        assert tag not in params["_meta"]
        send(id=rpc, result={"_meta": {relay: {"bindingId": binding}}})
        legacy_card("studio-manual-00000000-0000-4000-8000-000000000000")
    elif method == "session/load":
        assert params["sessionId"] == session
        binding = params["_meta"][relay]["bindingId"]
        assert len(params["_meta"][tag]["proof"]) == 128
        card(rpc, "profile-reselection", "load", {"_meta": {relay: {"bindingId": binding}}})
    elif method == select:
        card(rpc, "project-file-create", params["_meta"][tag]["operation"], {"finished": True})
    elif method == barrier:
        if params["payload"].get("withdraw"):
            for request in list(pending):
                send(method="$/cancel_request", params={"requestId": request})
                outer, _ = pending.pop(request)
                send(id=outer, result={"withdrawn": True})
        send(id=rpc, result={"barrier": True})
    elif method is None and legacy:
        with (root / "legacy-replies").open("a") as f:
            print(line.rstrip(), file=f)
        legacy_card((root / "legacy-id").read_text())
    elif method is None:
        with (root / "peer-replies").open("a") as f:
            print(line.rstrip(), file=f)
        assert rpc in pending and len(req["result"]["_meta"][tag]["proof"]) == 128
        outer, result = pending.pop(rpc)
        send(id=outer, result=result)
    elif method:
        send(id=rpc, result={})
