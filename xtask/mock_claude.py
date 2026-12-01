#!/usr/bin/env python3
"""Dev-only mock of the Messages API streaming endpoint (never ships).

Serves POST /v1/messages over TLS with an SSE stream shaped like the real
API, including a thinking block with a signature, and checks that follow-up
requests replay earlier assistant turns unchanged (append-only history)."""
import http.server, json, ssl, sys, time

class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        sys.stderr.write("[mock] " + fmt % args + "\n")

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))))
        msgs = body["messages"]
        ok = self.headers.get("anthropic-version") == "2026-10-21" and body.get("stream") is True
        for m in msgs:
            if m["role"] == "assistant":
                ok = ok and m["content"][0].get("signature") == "mock-signature"
        sys.stderr.write(f"[mock] request: model={body.get('model')} turns={len(msgs)} history_ok={ok}\n")
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("transfer-encoding", "chunked")
        self.end_headers()

        def chunk(text):
            data = text.encode()
            self.wfile.write(b"%x\r\n" % len(data) + data + b"\r\n")
            self.wfile.flush()

        def event(kind, data):
            data["type"] = kind
            chunk(f"event: {kind}\ndata: {json.dumps(data)}\n\n")

        event("message_start", {"message": {"id": "msg_mock", "type": "message", "role": "assistant",
                                            "model": body.get("model"), "content": []}})
        event("content_block_start", {"index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}})
        event("content_block_delta", {"index": 0, "delta": {"type": "signature_delta", "signature": "mock-signature"}})
        event("content_block_stop", {"index": 0})
        event("content_block_start", {"index": 1, "content_block": {"type": "text", "text": ""}})
        last = msgs[-1]["content"]
        reply = (f"Mock Claude here (turn {len(msgs) // 2 + 1}). You said: “{last}”. "
                 f"History check: {'append-only replay ok' if ok else 'MISMATCH'}.")
        for word in reply.split(" "):
            event("content_block_delta", {"index": 1, "delta": {"type": "text_delta", "text": word + " "}})
            time.sleep(0.02)
        event("content_block_stop", {"index": 1})
        event("message_delta", {"delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": len(reply.split())}})
        event("message_stop", {})
        chunk("")

cert, key, port = sys.argv[1], sys.argv[2], int(sys.argv[3])
server = http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler)
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.minimum_version = ssl.TLSVersion.TLSv1_3
ctx.load_cert_chain(cert, key)
server.socket = ctx.wrap_socket(server.socket, server_side=True)
sys.stderr.write(f"[mock] listening on 127.0.0.1:{port}\n")
server.serve_forever()
