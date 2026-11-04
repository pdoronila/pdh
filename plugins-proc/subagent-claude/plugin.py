#!/usr/bin/env python3
"""PDH subagent tool: runs a task with the Claude Code CLI in print mode.

Tool `claude.task {prompt}`: starts `claude -p <prompt> --output-format
stream-json --verbose` in the workspace, streams the agent's messages as
tool output, and returns the final result (text, turns, cost). The task
runs under Claude Code's own permissions (`permission_mode`,
`allowed_tools` in config); PDH's policy decides whether the tool may run
at all (ask by default).
"""

import json
import subprocess
import sys

CONFIG = {}
WORKSPACE = "."

SYSTEM = (
    "You are running as a subagent tool called by PDH, another agent harness. "
    "Do the task in the current directory and finish with a short summary of "
    "what you did and what you found."
)

SPECS = [
    {
        "name": "claude.task",
        "description": "Delegate a self-contained coding task to a Claude Code subagent "
        "working in the same workspace. Returns its final summary.",
        "input_schema": {
            "type": "object",
            "properties": {"prompt": {"type": "string", "description": "The task, with all context it needs."}},
            "required": ["prompt"],
        },
    }
]


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def emit(topic, payload, cause=None):
    params = {"topic": topic, "payload": payload}
    if cause is not None:
        params["cause"] = cause
    send({"jsonrpc": "2.0", "method": "host.emit", "params": params})


def summarize(event):
    """One line of output for a stream-json event, or None."""
    kind = event.get("type")
    if kind == "assistant":
        parts = []
        for block in event.get("message", {}).get("content", []):
            if block.get("type") == "text" and block.get("text"):
                parts.append(block["text"])
            elif block.get("type") == "tool_use":
                parts.append(f"[{block.get('name')}] {json.dumps(block.get('input'))[:200]}")
        return "\n".join(parts) or None
    if kind == "system" and event.get("subtype") == "init":
        return f"subagent started (model {event.get('model', '?')})"
    return None


def task(args):
    data = args.get("input") or {}
    prompt = data.get("prompt")
    if not prompt:
        return {"result": {"status": "error", "message": "claude.task needs a prompt"}}
    call_id, cause = args.get("call_id"), args.get("cause")
    argv = [
        CONFIG.get("claude_bin", "claude"),
        "-p",
        prompt,
        "--output-format",
        "stream-json",
        "--verbose",
        "--append-system-prompt",
        SYSTEM,
    ]
    if CONFIG.get("model"):
        argv += ["--model", CONFIG["model"]]
    if CONFIG.get("permission_mode"):
        argv += ["--permission-mode", CONFIG["permission_mode"]]
    if CONFIG.get("allowed_tools"):
        argv += ["--allowedTools", ",".join(CONFIG["allowed_tools"])]
    if CONFIG.get("max_turns"):
        argv += ["--max-turns", str(CONFIG["max_turns"])]
    try:
        proc = subprocess.Popen(
            argv, cwd=WORKSPACE, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True,
        )
    except OSError as e:
        return {"result": {"status": "error", "message": f"starting claude: {e}"}}
    result, seq = None, 0
    for line in proc.stdout:
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        if event.get("type") == "result":
            result = event
        text = summarize(event)
        if text:
            emit("tool.call.output", {"call_id": call_id, "seq": seq, "text": text}, cause)
            seq += 1
    try:
        proc.wait(timeout=CONFIG.get("timeout_s", 1800))
    except subprocess.TimeoutExpired:
        proc.kill()
        return {"result": {"status": "error", "message": "subagent timed out"}}
    if result is None or proc.returncode != 0:
        err = proc.stderr.read().strip()[-2000:]
        return {"result": {"status": "error", "message": f"claude exited {proc.returncode}: {err}"}}
    output = {
        "text": result.get("result", ""),
        "turns": result.get("num_turns"),
        "cost_usd": result.get("total_cost_usd"),
        "session": result.get("session_id"),
    }
    status = "error" if result.get("is_error") else "ok"
    if status == "error":
        return {"result": {"status": "error", "message": output["text"] or result.get("subtype", "error")}}
    return {"result": {"status": "ok", "output": output}}


def handle(message):
    global CONFIG, WORKSPACE
    method, params = message.get("method"), message.get("params") or {}
    if method == "initialize":
        CONFIG = params.get("config") or {}
        WORKSPACE = params.get("workspace") or "."
        return {}
    if method == "service.call":
        if params.get("method") == "specs":
            return SPECS
        if params.get("method") == "invoke":
            args = params.get("args") or {}
            if args.get("name") == "claude.task":
                return task(args)
            return {"result": {"status": "error", "message": f"unknown tool {args.get('name')}"}}
    raise ValueError(f"unknown method {method}")


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        message = json.loads(line)
        if "id" not in message or "method" not in message:
            continue
        try:
            send({"jsonrpc": "2.0", "id": message["id"], "result": handle(message)})
        except Exception as e:  # noqa: BLE001
            send({"jsonrpc": "2.0", "id": message["id"], "error": {"code": -32000, "message": str(e)}})


if __name__ == "__main__":
    main()
