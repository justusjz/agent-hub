"""A stand-in for the Messages API. An agent does what a message "SCRIPT <json>" tells it:
a list of turns, each a list of [tool, input] or an object {"error": status}, {"stop": reason} or
{"tokens": n, "do": [...]}. The number -1 stands for the message with the script, and @BIG@ for a
long string."""
import json, re, threading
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
    if len(m) > 1 and not any(p["messages"] == m[: len(p["messages"])] for p in requests if len(p["messages"]) < len(m)):
        problems.append("the history was changed")


def fill(x, id):
    if isinstance(x, dict): return {k: fill(v, id) for k, v in x.items()}
    if isinstance(x, list): return [fill(v, id) for v in x]
    if isinstance(x, str) and not x.startswith("SCRIPT"): return x.replace("@BIG@", "x" * 200000)
    return id if x == -1 else x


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
        if self.path.startswith("/v1/models"):
            if (self.headers["authorization"], self.headers["x-api-key"]) != ("Bearer second-key", "second-key"):
                return self.reply(401, {})
            return self.reply(200, {"object": "list", "data": [{"id": "other-model"}, {"id": "claude-haiku-5-5"}, {"id": "cheap-model", "owned_by": "x"}]})
        with lock:
            self.reply(200, {"requests": requests, "problems": problems})

    def do_POST(self):
        r = json.loads(self.rfile.read(int(self.headers["content-length"])))
        with lock:
            check(r)
            used = (self.headers["authorization"], self.headers["x-api-key"], r["model"])
            key = "second-key" if used[2] == "cheap-model" else "test"
            if used[:2] != (f"Bearer {key}", key) or used[2] not in ("other-model", "claude-opus-5-6", "cheap-model") or "fallbacks" in r:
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
        content += [{"type": "tool_use", "id": f"toolu_{n}_{i}", "name": t, "input": x} for i, (t, x) in enumerate(turn)]
        if turn:
            stop = "tool_use"
        else:
            content.append({"type": "text", "text": "ok"})
        self.reply(200, {
            "id": f"msg_{n}", "type": "message", "role": "assistant", "model": r["model"], "content": content,
            "stop_reason": stop, "stop_sequence": None,
            "usage": {"input_tokens": tokens, "output_tokens": 100, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0},
        })


ThreadingHTTPServer(("0.0.0.0", 80), Handler).serve_forever()
