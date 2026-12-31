#!/usr/bin/env python3
"""Independent stdlib scorer/embedding provider for E2E-028/029.

The driver controls failure modes only through HTTP.  No state is shared with the
Rust test process.  Endpoints:
  POST /score
  POST /v1/embeddings
  GET  /stats
  POST /control  {"mode": "normal|500|count_mismatch|bad_index|bad_dim|bad_json"}
"""

import argparse
import json
import os
import re
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class ProviderState:
    def __init__(self):
        self.lock = threading.Lock()
        self.mode = "normal"
        self.score_requests = 0
        self.embedding_requests = 0
        self.control_requests = 0
        self.last_score = None
        self.last_embedding = None

    def set_mode(self, mode):
        with self.lock:
            self.mode = mode
            self.control_requests += 1

    def snapshot(self):
        with self.lock:
            return {
                "pid": os.getpid(),
                "mode": self.mode,
                "score_requests": self.score_requests,
                "embedding_requests": self.embedding_requests,
                "control_requests": self.control_requests,
                "last_score": self.last_score,
                "last_embedding": self.last_embedding,
            }


STATE = ProviderState()
VALID_MODES = {
    "normal",
    "500",
    "count_mismatch",
    "bad_index",
    "bad_dim",
    "bad_json",
}


def score_for(text):
    """Stable non-input ordering: n2 > n3 > n1; fallback is deterministic."""
    match = re.search(r"n(\d+)$", text)
    if match:
        rank = int(match.group(1))
        return {1: 0.15, 2: 0.95, 3: 0.55}.get(rank, 0.25)
    return 0.4


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, _format, *_args):
        pass

    def read_json(self):
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length)
        return json.loads(raw.decode("utf-8"))

    def send_bytes(self, status, body, content_type="application/json"):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def send_json(self, status, value):
        self.send_bytes(
            status,
            json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8"),
        )

    def do_GET(self):
        if self.path == "/stats":
            self.send_json(200, STATE.snapshot())
        else:
            self.send_json(404, {"error": "not_found"})

    def do_POST(self):
        if self.path == "/control":
            try:
                body = self.read_json()
                mode = body.get("mode")
            except (ValueError, TypeError, json.JSONDecodeError):
                self.send_json(400, {"error": "bad_json"})
                return
            if mode not in VALID_MODES:
                self.send_json(400, {"error": "unknown_mode", "mode": mode})
                return
            STATE.set_mode(mode)
            self.send_json(200, {"mode": mode})
            return

        if self.path == "/score":
            self.handle_score()
            return
        if self.path == "/v1/embeddings":
            self.handle_embeddings()
            return
        self.send_json(404, {"error": "not_found"})

    def handle_score(self):
        try:
            body = self.read_json()
        except (ValueError, TypeError, json.JSONDecodeError):
            self.send_json(400, {"error": "bad_json"})
            return
        with STATE.lock:
            STATE.score_requests += 1
            mode = STATE.mode
            STATE.last_score = {
                "body": body,
                "authorization": self.headers.get("Authorization"),
            }
        if mode == "500":
            self.send_json(500, {"error": "forced_score_failure"})
            return
        if mode == "bad_json":
            self.send_bytes(200, b"{not-json")
            return
        candidates = body.get("candidates", [])
        scores = [score_for(candidate.get("text", "")) for candidate in candidates]
        if mode == "count_mismatch" and scores:
            scores.pop()
        self.send_json(200, {"scores": scores, "token_usage": 23})

    def handle_embeddings(self):
        try:
            body = self.read_json()
        except (ValueError, TypeError, json.JSONDecodeError):
            self.send_json(400, {"error": "bad_json"})
            return
        with STATE.lock:
            STATE.embedding_requests += 1
            mode = STATE.mode
            STATE.last_embedding = {
                "body": body,
                "authorization": self.headers.get("Authorization"),
            }
        if mode == "500":
            self.send_json(500, {"error": "forced_embedding_failure"})
            return
        if mode == "bad_json":
            self.send_bytes(200, b"[not-json")
            return

        inputs = body.get("input", [])
        data = []
        for index, _text in enumerate(inputs):
            vector = [index + 0.1, index + 0.2, index + 0.3]
            if mode == "bad_dim":
                vector = vector[:2]
            response_index = index
            if mode == "bad_index" and index == len(inputs) - 1 and inputs:
                response_index = 0
            data.append({"object": "embedding", "index": response_index, "embedding": vector})
        if mode == "count_mismatch" and data:
            data.pop()
        # Deliberately reverse normal output: the production adapter must restore
        # request order using each item's OpenAI-compatible index field.
        data.reverse()
        self.send_json(
            200,
            {
                "object": "list",
                "model": body.get("model"),
                "data": data,
                "usage": {"prompt_tokens": 11, "total_tokens": 17},
            },
        )


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, required=True)
    args = parser.parse_args()
    server = ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    server.daemon_threads = True
    server.serve_forever()


if __name__ == "__main__":
    main()
