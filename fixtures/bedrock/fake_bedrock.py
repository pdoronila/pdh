#!/usr/bin/env python3
"""A fake Bedrock ConverseStream endpoint for PDH's model-bedrock tests.

  fake_bedrock.py SCRIPT.json REQUESTS.jsonl PORT_FILE

Each POST /model/<id>/converse-stream takes the next entry of the script:
  {"status": 429, "body": {...}}            an HTTP error
  {"exception": "throttlingException"}      a 200 whose stream is an exception
  {"text": "...", "tool": {"name": "fs__read", "input": {...}}, "usage": [in, out]}
Requests (method, path, headers, body) are appended to REQUESTS.jsonl.
Frames use the real event-stream encoding (CRC32 on prelude and message).
"""

import json
import os
import struct
import sys
import threading
import time
import zlib
import socketserver
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Server(ThreadingHTTPServer):
    """ThreadingHTTPServer without HTTPServer.server_bind's getfqdn: on some
    macOS CI runners the reverse lookup of 127.0.0.1 waits 35s for DNS."""

    def server_bind(self):
        socketserver.TCPServer.server_bind(self)
        self.server_name = self.server_address[0]
        self.server_port = self.server_address[1]


def frame(headers, payload):
    h = b""
    for k, v in headers.items():
        kb, vb = k.encode(), v.encode()
        h += bytes([len(kb)]) + kb + bytes([7]) + struct.pack(">H", len(vb)) + vb
    body = json.dumps(payload).encode()
    total = 12 + len(h) + len(body) + 4
    prelude = struct.pack(">II", total, len(h))
    prelude += struct.pack(">I", zlib.crc32(prelude) & 0xFFFFFFFF)
    msg = prelude + h + body
    return msg + struct.pack(">I", zlib.crc32(msg) & 0xFFFFFFFF)


def event(kind, payload):
    return frame({":event-type": kind, ":message-type": "event", ":content-type": "application/json"}, payload)


class Handler(BaseHTTPRequestHandler):
    script = []
    log = ""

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
        with open(Handler.log, "a") as f:
            f.write(json.dumps({"path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()},
                                "body": json.loads(body or b"{}")}) + "\n")
        step = Handler.script.pop(0) if Handler.script else {"text": "(script exhausted)"}
        if "status" in step:
            data = json.dumps(step.get("body", {"message": "error"})).encode()
            self.send_response(step["status"])
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        out = event("messageStart", {"role": "assistant"})
        if "exception" in step:
            out += frame({":message-type": "exception", ":exception-type": step["exception"],
                          ":content-type": "application/json"}, {"message": "slow down"})
        else:
            i = 0
            if step.get("text"):
                out += event("contentBlockDelta", {"contentBlockIndex": i, "delta": {"text": step["text"]}})
                out += event("contentBlockStop", {"contentBlockIndex": i})
                i += 1
            if step.get("tool"):
                t = step["tool"]
                out += event("contentBlockStart", {"contentBlockIndex": i, "start": {"toolUse": {"toolUseId": f"tu{i}", "name": t["name"]}}})
                raw = json.dumps(t["input"])
                for piece in (raw[: len(raw) // 2], raw[len(raw) // 2 :]):
                    out += event("contentBlockDelta", {"contentBlockIndex": i, "delta": {"toolUse": {"input": piece}}})
                out += event("contentBlockStop", {"contentBlockIndex": i})
            out += event("messageStop", {"stopReason": "tool_use" if step.get("tool") else "end_turn"})
            u = step.get("usage", [120, 30])
            out += event("metadata", {"usage": {"inputTokens": u[0], "outputTokens": u[1], "totalTokens": u[0] + u[1]}})
        self.send_response(200)
        self.send_header("Content-Type", "application/vnd.amazon.eventstream")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)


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
    Handler.script = json.load(open(sys.argv[1]))
    Handler.log = sys.argv[2]
    server = Server(("127.0.0.1", 0), Handler)
    with open(sys.argv[3] + ".tmp", "w") as f:
        f.write(str(server.server_address[1]))
    os.replace(sys.argv[3] + ".tmp", sys.argv[3])
    server.serve_forever()
