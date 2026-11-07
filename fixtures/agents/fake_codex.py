#!/usr/bin/env python3
"""Stands in for `codex exec --json ... <prompt>` in tests."""
import json
import sys

args = sys.argv[1:]
assert args[0] == "exec" and "--json" in args
prompt = args[-1]
out = [
    {"type": "thread.started", "thread_id": "t"},
    {"type": "turn.started"},
    {"type": "item.started", "item": {"id": "item_1", "type": "command_execution", "command": "bash -lc ls", "aggregated_output": "", "exit_code": None, "status": "in_progress"}},
    {"type": "item.completed", "item": {"id": "item_1", "type": "command_execution", "command": "bash -lc ls", "aggregated_output": "README.md\n", "exit_code": 0, "status": "completed"}},
    {"type": "item.completed", "item": {"id": "item_2", "type": "file_change", "changes": [{"path": "notes.txt", "kind": "add"}], "status": "completed"}},
    {"type": "item.completed", "item": {"id": "item_3", "type": "agent_message", "text": f"Codex done: {prompt}"}},
    {"type": "turn.completed", "usage": {"input_tokens": 2000, "cached_input_tokens": 0, "output_tokens": 300}},
]
for o in out:
    print(json.dumps(o), flush=True)
