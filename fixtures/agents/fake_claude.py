#!/usr/bin/env python3
"""Stands in for `claude -p ... --output-format stream-json` in tests."""
import json
import sys

args = sys.argv[1:]
prompt = args[args.index("-p") + 1]
assert "--output-format" in args and "stream-json" in args
out = [
    {"type": "system", "subtype": "init", "session_id": "fake"},
    {"type": "assistant", "message": {"content": [{"type": "text", "text": "Looking at the repo."},
                                                  {"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {"file_path": "README.md"}}]}},
    {"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "# sample repo"}]}},
    {"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "toolu_2", "name": "Bash", "input": {"command": "false"}}]}},
    {"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "toolu_2", "content": "exit 1", "is_error": True}]}},
    {"type": "result", "subtype": "success", "is_error": False, "num_turns": 3,
     "result": f"Claude done: {prompt}", "total_cost_usd": 0.0123,
     "usage": {"input_tokens": 1500, "output_tokens": 220, "cache_read_input_tokens": 800}},
]
for o in out:
    print(json.dumps(o), flush=True)
