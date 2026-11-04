#!/usr/bin/env python3
"""Example PDH process plugin: a tool provider written in plain Python.

Protocol (one JSON-RPC 2.0 message per line on stdin/stdout):
  host -> plugin  initialize {config, workspace}
  host -> plugin  service.call {service: "tool@1", method: "specs" | "invoke", args}
  plugin -> host  host.emit {topic, payload, cause}     (notification)

Tools:
  py.wordcount {path}  line/word/char counts of a workspace file, streamed
  py.crash     {}      exits mid-call (to exercise supervision)
"""

import json
import os
import sys

WORKSPACE = "."


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def emit(topic, payload, cause=None):
    params = {"topic": topic, "payload": payload}
    if cause is not None:
        params["cause"] = cause
    send({"jsonrpc": "2.0", "method": "host.emit", "params": params})


SPECS = [
    {
        "name": "py.wordcount",
        "description": "Count lines, words and characters in a workspace file.",
        "input_schema": {
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
        },
    },
    {
        "name": "py.crash",
        "description": "Test tool: the plugin process exits while handling it.",
        "input_schema": {"type": "object", "properties": {}},
    },
]


def resolve(path):
    root = os.path.realpath(WORKSPACE)
    full = os.path.realpath(os.path.join(root, path))
    if full != root and not full.startswith(root + os.sep):
        raise ValueError(f"{path} is outside the workspace")
    return full


def invoke(args):
    name = args.get("name")
    data = args.get("input") or {}
    call_id = args.get("call_id")
    cause = args.get("cause")
    if name == "py.crash":
        sys.stdout.flush()
        os._exit(3)
    if name == "py.wordcount":
        try:
            with open(resolve(data["path"]), encoding="utf-8", errors="replace") as f:
                text = f.read()
        except (OSError, ValueError, KeyError) as e:
            return {"result": {"status": "error", "message": str(e)}}
        counts = {
            "lines": text.count("\n"),
            "words": len(text.split()),
            "chars": len(text),
        }
        for i, (k, v) in enumerate(counts.items()):
            emit("tool.call.output", {"call_id": call_id, "seq": i, "text": f"{k}: {v}"}, cause)
        return {"result": {"status": "ok", "output": counts}}
    return {"result": {"status": "error", "message": f"unknown tool {name}"}}


def handle(message):
    global WORKSPACE
    method = message.get("method")
    params = message.get("params") or {}
    if method == "initialize":
        WORKSPACE = params.get("workspace") or "."
        return {}
    if method == "service.call":
        if params.get("method") == "specs":
            return SPECS
        if params.get("method") == "invoke":
            return invoke(params.get("args") or {})
        raise ValueError(f"unknown method {params.get('method')}")
    raise ValueError(f"unknown method {method}")


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        message = json.loads(line)
        if "id" not in message or "method" not in message:
            continue  # responses to our (non-existent) requests; notifications
        try:
            send({"jsonrpc": "2.0", "id": message["id"], "result": handle(message)})
        except Exception as e:  # noqa: BLE001 - report every failure to the host
            send({"jsonrpc": "2.0", "id": message["id"], "error": {"code": -32000, "message": str(e)}})


if __name__ == "__main__":
    main()
