"""A stand-in for the Messages API. An agent does what a message "SCRIPT <json>" tells it:
a list of turns, each a list of [tool, input] or an object {"error": status}, {"stop": reason} or
{"tokens": n, "do": [...]}. The number -1 stands for the message with the script, and @BIG@ for a
long string."""
import base64, hashlib, json, re, socket, struct, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

requests, problems, lock = [], [], threading.Lock()


def check(r):
    m = r["messages"]
    if r["model"] == "cheap-model":
        if "thinking" in r or "output_config" in r:
            problems.append("sent what this model does not know")
    elif r["thinking"] != {"type": "adaptive", "display": "summarized"}:
        problems.append("no readable thinking")
    if json.dumps(r).count('"cache_control": {') > 4:
        problems.append("more than 4 cache breakpoints")
    for a, b in zip(m, m[1:]):
        want = {c["id"] for c in a["content"] if c["type"] == "tool_use"} if a["role"] == "assistant" else set()
        got = {c["tool_use_id"] for c in b["content"] if c["type"] == "tool_result"} if isinstance(b["content"], list) else set()
        if want != got:
            problems.append(f"tool results do not match: {want} {got}")
    if len(m) > 1 and "was in Claude Code" not in json.dumps(m) and not any(p["messages"] == m[: len(p["messages"])] for p in requests if len(p["messages"]) < len(m)):
        problems.append("the history was changed")


def fill(x, id):
    if isinstance(x, dict): return {k: fill(v, id) for k, v in x.items()}
    if isinstance(x, list): return [fill(v, id) for v in x]
    if isinstance(x, str) and not x.startswith("SCRIPT"): return x.replace("@BIG@", "x" * 200000)
    return id if x == -1 else x


class Live:
    """A stand-in for GPT-Live. What the caller "says" is in the SDP offer, one line for each event:
    a=say:<ms>:<text>, a=ask:<ms> (the voice needs the agent), a=until::<text> (the hub wants that said),
    a=drop: (the connection) and a=bye: (the caller hangs up)."""
    sessions = {}

    def __init__(self, request):
        self.id, self.request, self.commands, self.answers = f"live_{len(Live.sessions) + 1}", request, [], 0
        self.script = re.findall(r"^a=(say|ask|drop|bye|until):(\d*):?(.*?)\r?$", request["transport"]["sdp"], re.M)
        self.sent, self.closed, self.n = [], False, 0
        Live.sessions[self.id] = self

    def event(self, type, **more):
        self.n += 1
        return {"type": type, "event_id": f"event_{self.n}", **more}

    def follow(self, h):
        """Plays the script over a WebSocket."""
        key = base64.b64encode(hashlib.sha1((h.headers["sec-websocket-key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest())
        h.wfile.write(b"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-accept: " + key + b"\r\n\r\n")
        gone = threading.Event()

        def send(e):
            data = json.dumps(e).encode()
            size = bytes([len(data)]) if len(data) < 126 else b"\x7e" + struct.pack(">H", len(data))
            h.wfile.write(b"\x81" + size + data)

        def receive():
            try:
                while head := h.rfile.read(2):
                    size = head[1] & 127
                    size = struct.unpack(">H", h.rfile.read(2))[0] if size == 126 else size
                    mask, data = h.rfile.read(4), h.rfile.read(size)
                    if head[0] & 15 != 1:
                        break
                    self.commands.append(json.loads(bytes(b ^ mask[i % 4] for i, b in enumerate(data))))
            except OSError:
                pass
            gone.set()

        threading.Thread(target=receive, daemon=True).start()
        for e in self.sent[-3:]:
            send(e) # like the real one, it repeats the last events
        h.close_connection = True
        while not gone.is_set():
            out = []
            if any(c["type"] == "session.close" for c in self.commands):
                out = [self.event("session.closed", reason="close_requested", usage={"seconds": 90})]
            elif self.script:
                kind, at, text = self.script[0]
                if kind == "until" and not any(c["type"] == "session.commentary.append" and text in c["content"] for c in self.commands):
                    time.sleep(0.1)
                    continue
                self.script.pop(0)
                if kind == "say":
                    for i, word in enumerate(re.findall(r"\s*\S+", text)):
                        out.append(self.event("session.input_transcript.delta", delta=word, start_ms=int(at) + i * 100, end_ms=int(at) + i * 100 + 100))
                elif kind == "ask":
                    out = [self.event("session.delegation.created", offset_ms=int(at), delegation={"id": f"item_{at}", "type": "delegation", "target": "client"}),
                           self.event("session.output_transcript.delta", delta="One moment.", start_ms=int(at) + 50, end_ms=int(at) + 500),
                           self.event("session.usage.updated", usage={"seconds": 60})]
                elif kind == "drop":
                    return
                elif kind == "bye":
                    out = [self.event("session.closed", reason="remote_hangup", usage={"seconds": 120})]
            for e in out:
                send(e)
                self.sent.append(e)
                if e["type"] == "session.closed":
                    self.closed = True
                    return
            time.sleep(0.1)


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *a): pass

    def reply(self, status, body):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == "/live":
            return self.reply(200, {s.id: {"request": s.request, "commands": s.commands, "closed": s.closed} for s in Live.sessions.values()})
        if found := re.fullmatch("/v1/live/sessions/(.+)/attach", self.path):
            if self.headers["authorization"] != "Bearer voice-key" or found[1] not in Live.sessions:
                return self.reply(401, {})
            try:
                return Live.sessions[found[1]].follow(self)
            finally:
                self.connection.shutdown(socket.SHUT_RDWR) # the other thread may still be reading
        if self.path.startswith("/v1/models"):
            if (self.headers["authorization"], self.headers["x-api-key"]) != ("Bearer second-key", "second-key"):
                return self.reply(401, {})
            return self.reply(200, {"object": "list", "data": [{"id": "other-model"}, {"id": "claude-haiku-5-5"}, {"id": "cheap-model", "owned_by": "x"}]})
        with lock:
            self.reply(200, {"requests": requests, "problems": problems})

    def do_POST(self):
        r = json.loads(self.rfile.read(int(self.headers["content-length"])))
        if self.path == "/v1/live/sessions":
            if self.headers["authorization"] != "Bearer voice-key":
                return self.reply(401, {"error": {"message": "Incorrect API key"}})
            return self.reply(201, {"session": {"id": Live(r).id}, "transport": {"type": "webrtc", "sdp": "v=0\r\nanswer\r\n" + ("m=video 9 x\r\n" if "m=video" in r["transport"]["sdp"] else "")}})
        if "count_tokens" in self.path:
            return self.reply(200, {"input_tokens": 1000})
        code = r.get("stream") # Claude Code, the hub never does this
        with lock:
            if not code:
                check(r)
            used = (self.headers["authorization"], self.headers["x-api-key"], r["model"])
            key = "second-key" if used[2] == "cheap-model" else "test"
            if code:
                names = {t["name"] for t in r["tools"]}
                if used != ("Bearer subscription-token", None, "claude-opus-5-6") or not all(n.startswith("mcp__hub__") for n in names) or len(names) != 14:
                    problems.append(f"wrong request of Claude Code: {used} {names}")
            elif used[:2] != (f"Bearer {key}", key) or used[2] not in ("other-model", "claude-opus-5-6", "cheap-model") or "fallbacks" in r:
                problems.append(f"wrong credentials, model or options: {used}")
            requests.append(r)
            n = len(requests)
        # Every reply so far did one turn. New scripts can arrive at any time and are appended.
        turns = []
        for m in r["messages"]:
            if m["role"] == "assistant":
                turns = turns[1:]
                continue
            texts = [m["content"]] if isinstance(m["content"], str) else [c["text"] for c in m["content"] if c["type"] == "text"]
            for text in texts:
                if "cut off and discarded" in text:
                    turns = turns[1:]  # that reply is not in the history
                found = re.findall(r'<message id="#(\d+)"[^>]*>\nSCRIPT (.*)', text.split("Your unfinished messages:")[-1])
                for id, script in found[-1:]:
                    turns = turns + fill(json.loads(script), int(id))
        if "This is a test of the connection" in json.dumps(r["messages"][0]):
            turns = [[["post_message", {"to": "parent", "body": "Red" if "image/png" in json.dumps(r["messages"][0]) else "?"}]]]
        turn, stop, tokens = turns[0] if turns else [], "end_turn", 1000
        if isinstance(turn, dict):
            if "error" in turn:
                return self.reply(turn["error"], {"type": "error", "error": {"type": "invalid_request_error", "message": "scripted error"}})
            stop, tokens, turn = turn.get("stop", stop), turn.get("tokens", tokens), turn.get("do", [])
        content = [{"type": "thinking", "thinking": "a thought", "signature": f"sig{n}"}]
        content += [{"type": "tool_use", "id": f"toolu_{n}_{i}", "name": "mcp__hub__" + t if code else t, "input": x} for i, (t, x) in enumerate(turn)]
        if turn:
            stop = "tool_use"
        else:
            content.append({"type": "text", "text": "ok"})
        message = {
            "id": f"msg_{n}", "type": "message", "role": "assistant", "model": r["model"], "content": content,
            "stop_reason": stop, "stop_sequence": None,
            "usage": {"input_tokens": tokens, "output_tokens": 100, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0},
        }
        return self.stream(message) if code else self.reply(200, message)

    def stream(self, m):
        events = [{"type": "message_start", "message": {**m, "content": [], "stop_reason": None, "usage": {**m["usage"], "output_tokens": 1}}}]
        for i, b in enumerate(m["content"]):
            if b["type"] == "tool_use":
                start, deltas = {**b, "input": {}}, [{"type": "input_json_delta", "partial_json": json.dumps(b["input"])}]
            elif b["type"] == "thinking":
                start, deltas = {**b, "thinking": "", "signature": ""}, [{"type": "thinking_delta", "thinking": b["thinking"]}, {"type": "signature_delta", "signature": b["signature"]}]
            else:
                start, deltas = {**b, "text": ""}, [{"type": "text_delta", "text": b["text"]}]
            events += [{"type": "content_block_start", "index": i, "content_block": start}]
            events += [{"type": "content_block_delta", "index": i, "delta": d} for d in deltas] + [{"type": "content_block_stop", "index": i}]
        events += [{"type": "message_delta", "delta": {"stop_reason": m["stop_reason"], "stop_sequence": None}, "usage": {"output_tokens": m["usage"]["output_tokens"]}}, {"type": "message_stop"}]
        data = "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events).encode()
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


ThreadingHTTPServer(("0.0.0.0", 80), Handler).serve_forever()
