#!/usr/bin/env python3
"""Fake model APIs for PDH's provider tests (stdlib only).

  fake_llm.py anthropic|openai SCRIPT.json REQUESTS.jsonl PORT_FILE

anthropic: POST /v1/messages, Messages API SSE.
openai:    POST .../chat/completions, OpenAI-style SSE with usage.

Each request takes the next script entry; when the script runs out, the
entry named "default" in a script object is used ({"steps": [...],
"default": {...}}), so concurrent workers can share one fake.
  {"status": 429}                                     an HTTP error
  {"text": "...", "tools": [{"name": ..., "input": {...}}], "usage": [in, out]}
Requests (path, headers, body) are appended to REQUESTS.jsonl.
"""

import json
import os
import sys
import threading
import time
import socketserver
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Server(ThreadingHTTPServer):
    """ThreadingHTTPServer without HTTPServer.server_bind's getfqdn: on some
    macOS CI runners the reverse lookup of 127.0.0.1 waits 35s for DNS."""

    def server_bind(self):
        socketserver.TCPServer.server_bind(self)
        self.server_name = self.server_address[0]
        self.server_port = self.server_address[1]

LOCK = threading.Lock()


class Handler(BaseHTTPRequestHandler):
    mode = "anthropic"
    steps = []
    default = None
    log = ""
    count = 0

    def log_message(self, *args):
        pass

    def read_body(self):
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            body = b""
            while True:
                size = int(self.rfile.readline().strip().split(b";")[0], 16)
                if size == 0:
                    self.rfile.readline()
                    return body
                body += self.rfile.read(size)
                self.rfile.readline()
        return self.rfile.read(int(self.headers.get("Content-Length", 0)))

    def do_POST(self):
        body = self.read_body()
        with LOCK:
            Handler.count += 1
            step = Handler.steps.pop(0) if Handler.steps else Handler.default
            with open(Handler.log, "a") as f:
                f.write(json.dumps({"path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()},
                                    "body": json.loads(body or b"{}")}) + "\n")
        if step is None:
            step = {"status": 500}
        if "status" in step:
            data = json.dumps({"type": "error", "error": {"type": "rate_limit_error", "message": "rate limited"}}).encode()
            self.send_response(step["status"])
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        out = (anthropic if Handler.mode == "anthropic" else openai)(step)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)


def sse(event, data):
    head = f"event: {event}\n" if event else ""
    return (head + "data: " + json.dumps(data) + "\n\n").encode()


def anthropic(step):
    u = step.get("usage", [1000, 100])
    out = sse("message_start", {"type": "message_start", "message": {"usage": {"input_tokens": u[0], "output_tokens": 1}}})
    i = 0
    if step.get("text"):
        out += sse("content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "text", "text": ""}})
        out += sse("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "text_delta", "text": step["text"]}})
        out += sse("content_block_stop", {"type": "content_block_stop", "index": i})
        i += 1
    for n, tool in enumerate(step.get("tools", [])):
        out += sse("content_block_start", {"type": "content_block_start", "index": i,
                                           "content_block": {"type": "tool_use", "id": f"toolu_{i}_{n}", "name": tool["name"], "input": {}}})
        out += sse("content_block_delta", {"type": "content_block_delta", "index": i,
                                           "delta": {"type": "input_json_delta", "partial_json": json.dumps(tool["input"])}})
        out += sse("content_block_stop", {"type": "content_block_stop", "index": i})
        i += 1
    out += sse("message_delta", {"type": "message_delta", "delta": {"stop_reason": "tool_use" if step.get("tools") else "end_turn"},
                                 "usage": {"output_tokens": u[1]}})
    out += sse("message_stop", {"type": "message_stop"})
    return out


def openai(step):
    u = step.get("usage", [500, 50])
    out = b""
    if step.get("text"):
        out += sse(None, {"choices": [{"index": 0, "delta": {"content": step["text"]}}]})
    for n, tool in enumerate(step.get("tools", [])):
        out += sse(None, {"choices": [{"index": 0, "delta": {"tool_calls": [{"index": n, "id": f"call_{n}", "type": "function",
                                       "function": {"name": tool["name"], "arguments": json.dumps(tool["input"])}}]}}]})
    out += sse(None, {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls" if step.get("tools") else "stop"}]})
    out += sse(None, {"choices": [], "usage": {"prompt_tokens": u[0], "completion_tokens": u[1]}})
    out += b"data: [DONE]\n\n"
    return out


def exit_with_parent():
    """Exit when the process that started this fake (a test) is gone: a
    killed test must not leave its fake server running."""
    parent = os.getppid()

    def watch():
        while True:
            time.sleep(0.5)
            if os.getppid() != parent:
                os._exit(0)

    threading.Thread(target=watch, daemon=True).start()


if __name__ == "__main__":
    exit_with_parent()
    Handler.mode = sys.argv[1]
    script = json.load(open(sys.argv[2]))
    if isinstance(script, dict):
        Handler.steps, Handler.default = script.get("steps", []), script.get("default")
    else:
        Handler.steps = script
    Handler.log = sys.argv[3]
    server = Server(("127.0.0.1", 0), Handler)
    with open(sys.argv[4] + ".tmp", "w") as f:
        f.write(str(server.server_address[1]))
    os.replace(sys.argv[4] + ".tmp", sys.argv[4])
    server.serve_forever()
