#!/usr/bin/env python3
"""A tiny fake model provider for the conformance suite (docs/conformance.md).

It speaks two wires, on one port, with the standard library only:

  OpenAI Responses     POST /v1/responses (JSON, or SSE with "stream": true), POST /v1/responses/input_tokens,
                       POST /v1/responses/compact, DELETE /v1/responses/{id}
  Chat Completions     POST /v1/chat/completions (SSE)

The provider model name picks the script: "slow-model" streams for a few seconds (so a test can cancel it), anything else
answers at once. On the Chat Completions wire, "tool-model" answers with a tool call in pieces and "think-model" sends reasoning
text before its answer. It keeps nothing but a log of the calls it saw (GET /_log, POST /_reset), which a test reads to tell a call
the gateway passed through from one it emulated.

Usage: fake_upstream.py PORT_FILE   (binds a free loopback port and writes it to PORT_FILE)
"""

import json
import sys
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ANSWER = ["Hello", " from", " the", " fake", " upstream."]
USAGE = {
    "input_tokens": 12,
    "input_tokens_details": {"cached_tokens": 0},
    "output_tokens": 7,
    "output_tokens_details": {"reasoning_tokens": 0},
    "total_tokens": 19,
}
LOG = []
LOCK = threading.Lock()


def slow(model):
    return model.startswith("slow")


def response_object(body, status, text, response_id):
    output = []
    if status == "completed":
        output = [
            {
                "id": "msg_" + uuid.uuid4().hex,
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": text, "annotations": []}],
            }
        ]
    return {
        "id": response_id,
        "object": "response",
        "created_at": int(time.time()),
        "status": status,
        "background": False,
        "error": None,
        "incomplete_details": None,
        "instructions": body.get("instructions"),
        "metadata": body.get("metadata") or {},
        "model": body.get("model", "fast-model"),
        "output": output,
        "parallel_tool_calls": True,
        "temperature": body.get("temperature"),
        "tool_choice": "auto",
        "tools": [],
        "top_p": body.get("top_p"),
        "usage": USAGE if status == "completed" else None,
    }


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def read_json(self):
        length = int(self.headers.get("content-length") or 0)
        raw = self.rfile.read(length) if length else b"{}"
        try:
            return json.loads(raw)
        except ValueError:
            return {}

    def send_json(self, status, value):
        data = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def start_sse(self):
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("cache-control", "no-cache")
        self.send_header("connection", "close")
        self.end_headers()
        self.close_connection = True

    def event(self, name, data):
        payload = f"event: {name}\ndata: {json.dumps(data)}\n\n" if name else f"data: {data}\n\n"
        self.wfile.write(payload.encode())
        self.wfile.flush()

    def record(self, body=None):
        with LOCK:
            LOG.append(
                {
                    "method": self.command,
                    "path": self.path,
                    "model": (body or {}).get("model"),
                    "body": body,
                }
            )

    def do_GET(self):
        if self.path == "/_log":
            with LOCK:
                self.send_json(200, LOG)
        else:
            self.send_json(404, {"error": {"message": "not found", "type": "invalid_request_error"}})

    def do_DELETE(self):
        self.record()
        if self.path.startswith("/v1/responses/"):
            self.send_json(200, {"id": self.path.rsplit("/", 1)[1], "object": "response", "deleted": True})
        else:
            self.send_json(404, {"error": {"message": "not found", "type": "invalid_request_error"}})

    def do_POST(self):
        body = self.read_json()
        if self.path == "/_reset":
            with LOCK:
                LOG.clear()
            return self.send_json(200, {})
        self.record(body)
        model = body.get("model", "fast-model")
        if self.path == "/v1/responses":
            return self.answer_responses(body, model)
        if self.path == "/v1/responses/input_tokens":
            return self.send_json(200, {"object": "response.input_tokens", "input_tokens": 42})
        if self.path == "/v1/responses/compact":
            return self.send_json(
                200,
                {
                    "id": "resp_" + uuid.uuid4().hex,
                    "object": "response.compaction",
                    "created_at": int(time.time()),
                    "output": [
                        {"type": "compaction", "id": "cmp_" + uuid.uuid4().hex, "encrypted_content": "fake-upstream-blob"}
                    ],
                    "usage": {
                        "input_tokens": 30,
                        "input_tokens_details": {"cached_tokens": 0},
                        "output_tokens": 5,
                        "output_tokens_details": {"reasoning_tokens": 0},
                        "total_tokens": 35,
                    },
                },
            )
        if self.path == "/v1/chat/completions":
            return self.chat(body, model)
        self.send_json(404, {"error": {"message": "not found", "type": "invalid_request_error"}})

    def pause(self, model):
        if slow(model):
            time.sleep(0.25)

    def answer_responses(self, body, model):
        response_id = "resp_" + uuid.uuid4().hex
        text = "".join(ANSWER)
        if not body.get("stream"):
            return self.send_json(200, response_object(body, "completed", text, response_id))
        self.start_sse()
        seq = 0

        def emit(name, **fields):
            nonlocal seq
            self.event(name, {"type": name, "sequence_number": seq, **fields})
            seq += 1

        try:
            started = response_object(body, "in_progress", "", response_id)
            emit("response.created", response=started)
            emit("response.in_progress", response=started)
            item = {"id": "msg_1", "type": "message", "role": "assistant", "status": "in_progress", "content": []}
            emit("response.output_item.added", output_index=0, item=item)
            part = {"type": "output_text", "text": "", "annotations": []}
            emit("response.content_part.added", item_id="msg_1", output_index=0, content_index=0, part=part)
            # A slow script repeats the text so that it runs for seconds.
            pieces = ANSWER * (3 if slow(model) else 1)
            for piece in pieces:
                self.pause(model)
                emit(
                    "response.output_text.delta",
                    item_id="msg_1",
                    output_index=0,
                    content_index=0,
                    delta=piece,
                    logprobs=[],
                )
            text = "".join(pieces)
            emit("response.output_text.done", item_id="msg_1", output_index=0, content_index=0, text=text, logprobs=[])
            done_part = {"type": "output_text", "text": text, "annotations": []}
            emit("response.content_part.done", item_id="msg_1", output_index=0, content_index=0, part=done_part)
            done_item = {"id": "msg_1", "type": "message", "role": "assistant", "status": "completed", "content": [done_part]}
            emit("response.output_item.done", output_index=0, item=done_item)
            final = response_object(body, "completed", text, response_id)
            final["output"] = [done_item]
            emit("response.completed", response=final)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def chat(self, body, model):
        self.start_sse()
        chat_id = "chatcmpl-" + uuid.uuid4().hex

        def chunk(delta, finish=None):
            return {
                "id": chat_id,
                "object": "chat.completion.chunk",
                "created": int(time.time()),
                "model": model,
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
            }

        try:
            self.event(None, json.dumps(chunk({"role": "assistant", "content": ""})))
            finish = "stop"
            if model.startswith("tool"):
                call = {"index": 0, "id": "call_fake_1", "type": "function", "function": {"name": "get_weather", "arguments": ""}}
                self.event(None, json.dumps(chunk({"tool_calls": [call]})))
                for piece in ('{"city":', '"Paris"}'):
                    self.event(None, json.dumps(chunk({"tool_calls": [{"index": 0, "function": {"arguments": piece}}]})))
                finish = "tool_calls"
            else:
                if model.startswith("think"):
                    self.event(None, json.dumps(chunk({"reasoning_content": "Let me think."})))
                for piece in ANSWER * (3 if slow(model) else 1):
                    self.pause(model)
                    self.event(None, json.dumps(chunk({"content": piece})))
            self.event(None, json.dumps(chunk({}, finish)))
            usage = {"prompt_tokens": 12, "completion_tokens": 7, "total_tokens": 19}
            self.event(
                None,
                json.dumps(
                    {"id": chat_id, "object": "chat.completion.chunk", "created": int(time.time()), "model": model, "choices": [], "usage": usage}
                ),
            )
            self.event(None, "[DONE]")
        except (BrokenPipeError, ConnectionResetError):
            pass


def main():
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    with open(sys.argv[1], "w", encoding="utf-8") as handle:
        handle.write(str(server.server_address[1]))
    server.serve_forever()


if __name__ == "__main__":
    main()
