#!/usr/bin/env python3
"""Dev-only mock of the Messages API streaming endpoint (never ships).

Serves POST /v1/messages over TLS with an SSE stream shaped like the real
API, including a thinking block with a signature, and checks that follow-up
requests replay earlier assistant turns unchanged (append-only history).

With a tasks file (bench/tasks.txt) it plays the benchmark's oracle: when the
person's message is a task's "say:" text, it answers with tool_use blocks
carrying that task's programs, one per round, then a short text reply."""
import http.server, json, os, ssl, sys, time

ORACLE = {}
SKILLS = "."

def load_oracle(path):
    """ORACLE[say] = [(key or None, actions)]: like bench.rs, a variant
    `atrium[key]:` is used when the Vault's schema has that key."""
    global SKILLS
    SKILLS = os.path.join(os.path.dirname(path), "skills")
    say = None
    for line in open(path, encoding="utf-8"):
        line = line.strip()
        if line.startswith("["):
            say = None
        elif line.startswith("say:"):
            say = line[4:].strip()
        elif line.startswith("learn:") and " => " in line:
            phrase, prog = line[6:].split(" => ", 1)
            ORACLE.setdefault(phrase.strip(), []).append((None, [prog.strip()]))
        elif line.startswith("atrium") and say and ":" in line:
            head, body = line.split(":", 1)
            key = head[7:-1] if head.startswith("atrium[") else None
            if head == "atrium" or key:
                ORACLE.setdefault(say, []).append((key, [a.strip() for a in body.split(" ;; ")]))

def pick(variants, system):
    schema = system.split("What the Vault holds", 1)[-1] if "What the Vault holds" in system else ""
    keys = set(k.strip() for line in schema.splitlines() if ":" in line for k in line.split(":", 1)[1].split(","))
    for key, acts in reversed(variants):
        if key and key in keys:
            return acts
    return next((acts for key, acts in variants if key is None), None)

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
        # The turn starts at the person's last plain-text message.
        start = max((i for i, m in enumerate(msgs) if m["role"] == "user" and isinstance(m["content"], str)), default=0)
        said = msgs[start]["content"] if isinstance(msgs[start]["content"], str) else ""
        done = sum(1 for m in msgs[start + 1:] if m["role"] == "user")
        tools_ok = any(t.get("name") == "vault_query" for t in body.get("tools", []))
        if done and msgs[-1]["role"] == "user" and isinstance(msgs[-1]["content"], list):
            prev = [b.get("id") for b in msgs[-2]["content"] if b.get("type") == "tool_use"]
            got = [b.get("tool_use_id") for b in msgs[-1]["content"] if b.get("type") == "tool_result"]
            ok = ok and prev == got
        sys.stderr.write(f"[mock] request: model={body.get('model')} turns={len(msgs)} history_ok={ok} tools={tools_ok}\n")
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
        acts = pick(ORACLE[said], body.get("system", "")) if said in ORACLE else None
        if acts is not None and done < len(acts) and not acts[done].startswith(("unsupported", "undo", "@")):
            program = acts[done]
            if program.startswith("tool "):
                # A tool call with its whole input: tool NAME {json}.
                _, name, raw = program.split(" ", 2)
                raw = json.dumps(json.loads(raw))
            elif program.startswith("skill "):
                # A Weft skill, kept in bench/skills/NAME.weft.
                name = "run_skill"
                with open(os.path.join(SKILLS, program[6:].strip() + ".weft"), encoding="utf-8") as f:
                    raw = json.dumps({"source": f.read()})
            else:
                name = "vault_change" if program.split(" ")[0] in ("update", "delete", "create", "append", "export") else "vault_query"
                raw = json.dumps({"program": program})
            event("content_block_start", {"index": 1, "content_block": {"type": "tool_use", "id": f"toolu_mock{len(msgs)}",
                                                                         "name": name, "input": {}}})
            for i in range(0, len(raw), 24):
                event("content_block_delta", {"index": 1, "delta": {"type": "input_json_delta", "partial_json": raw[i:i + 24]}})
            event("content_block_stop", {"index": 1})
            event("message_delta", {"delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": len(raw) // 4}})
        else:
            event("content_block_start", {"index": 1, "content_block": {"type": "text", "text": ""}})
            last = msgs[-1]["content"]
            if acts is not None and acts and acts[0].startswith("unsupported"):
                reply = "I can't do that yet: " + acts[0].split(":", 1)[1].strip() + "."
            elif acts is not None:
                reply = "Done — it's on your screen."
            else:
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
if len(sys.argv) > 4:
    load_oracle(sys.argv[4])
    sys.stderr.write(f"[mock] oracle: {len(ORACLE)} tasks\n")
server = http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler)
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.minimum_version = ssl.TLSVersion.TLSv1_3
ctx.load_cert_chain(cert, key)
server.socket = ctx.wrap_socket(server.socket, server_side=True)
sys.stderr.write(f"[mock] listening on 127.0.0.1:{port}\n")
server.serve_forever()
