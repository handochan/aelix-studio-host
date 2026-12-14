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
session = "saved"
pending = {}
held_write = held_cancel = None
stalled = (root / "hold-stop-settlement").exists()
profile = "_aelix/session/profiles/use"
tools = "_aelix/session/tools/set-active"
legacy = (root / "legacy-id").exists()


def send(**frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)


def record(name, value):
    with (root / name).open("a") as f:
        print(value, file=f)


def legacy_card(tool_id):
    send(method="session/request_permission", id=tool_id, params={
        "sessionId": session, "toolCall": {"toolCallId": tool_id, "rawInput": {"description": tool_id}},
        "options": [{"optionId": "normal", "name": "Normal", "kind": "allow_once"}]})


def card(outer, purpose, operation, result):
    rpc = "permission-" + secrets.token_hex(16)
    nonce = secrets.token_hex(32)
    pending[rpc] = (outer, result, nonce)
    send(method="session/request_permission", id=rpc, params={
        "sessionId": session, "_meta": {tag: {"bindingId": binding, "nonce": nonce,
                                              "purpose": purpose, "operation": operation}},
        "toolCall": {"toolCallId": "reused-tool-id", "title": "mcp__aionui-team__save",
                     "rawInput": {"server_name": "aionui-team", "description": purpose}},
        "options": [{"optionId": "allow-once", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "reject-once", "name": "Decline", "kind": "reject_once"}],
    })


for raw in sys.stdin.buffer:
    if not raw.endswith(b"\n"):
        break
    line = raw.decode("utf-8")
    req = json.loads(line)
    method, rpc, params = req.get("method"), req.get("id"), req.get("params", {})
    if method == "initialize":
        assert params["clientCapabilities"]["_meta"][tag] == {"version": 1}
        send(id=rpc, result={"protocolVersion": 1, "agentInfo": {"name": "aelix-acp", "version": "test"},
                             "agentCapabilities": {"loadSession": True, "_meta": {
                                 **({} if legacy else {tag: {"version": 1}}),
                                 relay: {"version": 1, "requests": [select, profile, tools, barrier], "notifications": []}}}})
    elif method == "session/load" and legacy:
        binding = params["_meta"][relay]["bindingId"]
        assert tag not in params["_meta"]
        send(id=rpc, result={"_meta": {relay: {"bindingId": binding}}})
        legacy_card("ordinary-legacy-tool")
    elif method == "session/load":
        if (root / "exclusive-load").exists():
            import fcntl
            session_lease = (root / "exclusive-load").open("rb")
            fcntl.flock(session_lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
        assert params["sessionId"] == session
        binding = params["_meta"][relay]["bindingId"]
        assert tag not in params["_meta"]
        card(rpc, "profile-reselection", "load", {"_meta": {relay: {"bindingId": binding}}})
    elif method == tools:
        record("h1-frames", method)
        send(id=rpc, result={"accepted": True})
    elif method in (select, profile):
        record("h1-frames", method)
        if stalled and (held_write is not None or held_cancel is not None):
            send(id=rpc, result={"accepted": False, "reason": "busy"})
            continue
        if stalled:
            held_write = rpc
            (root / "write-entered").touch()
        if not params["payload"].get("beforeCard"):
            purpose = "project-file-create" if method == select else "profile-reselection"
            card(rpc, purpose, params["_meta"][tag]["operation"], {"finished": True})
    elif method == "session/cancel" and rpc is None:
        # A turn Stop is the standard notification and has no reply.
        record("notified-cancels", params["sessionId"])
    elif method == "session/cancel" and held_write is not None:
        assert rpc is not None and params == {"sessionId": session}
        held_cancel = rpc
        (root / "cancel-entered").touch()
        for request in list(pending):
            send(method="$/cancel_request", params={"requestId": request})
            pending.pop(request)
    elif method == "session/cancel" and rpc is not None:
        for request in list(pending):
            outer, _, _ = pending.pop(request)
            send(method="$/cancel_request", params={"requestId": request})
            send(id=outer, result={"withdrawn": True})
        override = root / "cancel-reply"
        send(id=rpc, **(json.loads(override.read_text()) if override.exists() else {"result": {}}))
    elif method == "session/prompt":
        record("prompts", params["sessionId"])
        send(id=rpc, result={"stopReason": "end_turn"})
    elif method == barrier:
        release = params["payload"].get("release")
        if release == "write":
            assert held_write is not None
            send(id=held_write, result={"withdrawn": True})
            held_write = None
        if release in ("cancel", "cancel-error"):
            assert held_cancel is not None
            if release == "cancel":
                send(id=held_cancel, result={})
            else:
                send(id=held_cancel, error={"code": -32603, "message": "Native cancel failed"})
            held_cancel = None
        if params["payload"].get("withdraw"):
            for request in list(pending):
                send(method="$/cancel_request", params={"requestId": request})
                outer, _, _ = pending.pop(request)
                send(id=outer, result={"withdrawn": True})
        send(id=rpc, result={"barrier": True})
    elif method is None and legacy:
        with (root / "legacy-replies").open("a") as f:
            print(line.rstrip(), file=f)
        if rpc == "ordinary-legacy-tool":
            legacy_card((root / "legacy-id").read_text())
    elif method is None:
        with (root / "peer-replies").open("a") as f:
            print(line.rstrip(), file=f)
        outer, result, nonce = pending.pop(rpc)
        option = req["result"]["outcome"]["optionId"]
        assert option in ("allow-once", "reject-once")
        assert req["result"] == {"outcome": {"outcome": "selected", "optionId": option},
                                 "_meta": {tag: {"nonce": nonce}}}
        if held_write == outer:
            held_write = None
            (root / "approved-effect").write_text(str(outer))
        send(id=outer, result=result)
    elif method:
        send(id=rpc, result={})

# The cancellation regression aborts the service request after its peer has
# received EOF, while this exact process still owns the exclusive load lock.
if (root / "hold-at-eof").exists():
    import time
    (root / "reaping").touch()
    until = time.monotonic() + 15
    while not (root / "release-reap").exists() and time.monotonic() < until:
        time.sleep(0.005)
