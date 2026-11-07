#!/usr/bin/env python3
"""A fake Agent Client Protocol agent (JSON-RPC over stdio) for tests.

On session/prompt it streams a message chunk, announces a tool call, asks
permission for it, and completes or fails the call depending on the answer.
"""
import json
import sys


def send(m):
    sys.stdout.write(json.dumps(m) + "\n")
    sys.stdout.flush()


def update(session, u):
    send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session, "update": u}})


def read():
    line = sys.stdin.readline()
    return json.loads(line) if line else None


while True:
    m = read()
    if m is None:
        break
    method, mid, p = m.get("method"), m.get("id"), m.get("params") or {}
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": "s1"}})
    elif method == "session/prompt":
        s = p["sessionId"]
        update(s, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Working. "}})
        update(s, {"sessionUpdate": "tool_call", "toolCallId": "call_1", "title": "Edit a.txt", "kind": "edit",
                   "status": "pending", "rawInput": {"path": "a.txt"}})
        send({"jsonrpc": "2.0", "id": 900, "method": "session/request_permission", "params": {
            "sessionId": s, "toolCall": {"toolCallId": "call_1", "title": "Edit a.txt", "kind": "edit", "rawInput": {"path": "a.txt"}},
            "options": [{"optionId": "yes", "name": "Allow", "kind": "allow_once"},
                        {"optionId": "no", "name": "Reject", "kind": "reject_once"}]}})
        answer = read()
        chosen = ((answer or {}).get("result") or {}).get("outcome", {}).get("optionId")
        if chosen == "yes":
            update(s, {"sessionUpdate": "tool_call_update", "toolCallId": "call_1", "status": "completed", "rawOutput": "edited a.txt"})
            update(s, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "ACP done."}})
        else:
            update(s, {"sessionUpdate": "tool_call_update", "toolCallId": "call_1", "status": "failed", "rawOutput": "permission denied"})
            update(s, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "ACP stopped."}})
        send({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
